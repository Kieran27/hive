//! How to launch, resume and hook each agent CLI.
//!
//! Status flows back through `hive notify`, which agents run from their hook
//! mechanisms with `HIVE_SESSION_ID` in the environment:
//! - claude: `--settings <state>/claude-hooks.json` adds hook commands without
//!   touching any file in the repo;
//! - codex: `-c notify=[…]` and `-c hooks.<Event>=[…]` per launch, so
//!   `~/.codex/config.toml` is untouched. Codex asks once to trust hooks that
//!   arrive this way; until then only `notify` (turn completion) reports.
//!
//! Hooks fire inside subagents too, with `agent_id` set, which is what lets
//! the daemon attribute child activity to the exact parent session.

use std::path::Path;

use serde_json::json;

use crate::config::AgentCommand;
use crate::protocol::SessionKind;

/// Marker present in every hook command hive writes.
pub const HOOK_MARKER: &str = "hive-managed-hook";

/// Claude hook events hive listens to.
pub const CLAUDE_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "Notification",
    "PermissionRequest",
    "SubagentStart",
    "SubagentStop",
    "Stop",
    "Interrupt",
    "SessionEnd",
];

/// Codex hook events hive listens to. Codex rejects unknown names at
/// startup, so this must only list events it defines (checked against
/// codex-cli 0.179: it has no PostToolUseFailure or Notification).
pub const CODEX_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PermissionRequest",
    "SubagentStart",
    "SubagentStop",
    "Stop",
    "Interrupt",
    "SessionEnd",
];

fn hook_command(hive_bin: Option<&Path>, agent: &str, ev: &str) -> String {
    let bin = match hive_bin {
        Some(b) => serde_json::to_string(&b.display().to_string()).unwrap_or_default(),
        None => "\"$HIVE_BIN\"".into(),
    };
    format!(
        "[ -n \"$HIVE_SESSION_ID\" ] && {bin} notify --agent {agent} --event {ev} || true # {HOOK_MARKER}"
    )
}

/// The settings JSON passed with `claude --settings`.
pub fn claude_hook_settings() -> serde_json::Value {
    let mut hooks = serde_json::Map::new();
    for ev in CLAUDE_EVENTS {
        let cmd = format!(
            "[ -n \"$HIVE_BIN\" ] && {}",
            hook_command(None, "claude", ev)
        );
        hooks.insert(
            ev.to_string(),
            json!([{ "matcher": "", "hooks": [{ "type": "command", "command": cmd, "timeout": 10 }] }]),
        );
    }
    json!({ "hooks": hooks })
}

/// `-c hooks.<Event>=[…]` overrides that route codex hooks to `hive notify`.
pub fn codex_hook_overrides(hive_bin: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for ev in CODEX_EVENTS {
        let cmd =
            serde_json::to_string(&hook_command(Some(hive_bin), "codex", ev)).unwrap_or_default();
        out.push("-c".into());
        out.push(format!(
            "hooks.{ev}=[{{hooks=[{{type=\"command\",command={cmd},timeout=10}}]}}]"
        ));
    }
    out
}

/// Argv to start an agent (not yet wrapped in a shell). `codex_hooks` adds
/// the hook overrides (only for a codex that supports them).
pub fn launch_argv(
    kind: &SessionKind,
    cmd: &AgentCommand,
    hive_bin: &Path,
    claude_settings: &Path,
    resume: Option<&str>,
    codex_hooks: bool,
) -> Vec<String> {
    let mut argv = vec![cmd.cmd.clone()];
    match kind {
        SessionKind::Claude => {
            argv.extend(cmd.args.iter().cloned());
            if let Some(id) = resume {
                argv.push("--resume".into());
                argv.push(id.into());
            }
            argv.push("--settings".into());
            argv.push(claude_settings.display().to_string());
        }
        SessionKind::Codex => {
            if let Some(id) = resume {
                argv.push("resume".into());
                argv.push(id.into());
            }
            argv.extend(cmd.args.iter().cloned());
            argv.push("-c".into());
            argv.push(codex_notify_override(hive_bin));
            if codex_hooks {
                argv.extend(codex_hook_overrides(hive_bin));
            }
        }
        _ => {}
    }
    argv
}

/// `notify=["/path/hive","notify","--agent","codex"]`; codex appends the JSON
/// payload as the last argument.
pub fn codex_notify_override(hive_bin: &Path) -> String {
    let arr = json!([
        hive_bin.display().to_string(),
        "notify",
        "--agent",
        "codex",
        "--event",
        "notify"
    ]);
    format!("notify={arr}")
}

/// The agent's own session id from a hook payload.
pub fn agent_session_id(agent: &str, payload: &serde_json::Value) -> Option<String> {
    // Hooks fired inside a subagent carry the parent's session too, but
    // never let them move the resume id.
    if payload.get("agent_id").is_some_and(|v| !v.is_null()) {
        return None;
    }
    let get = |k: &str| payload.get(k).and_then(|v| v.as_str()).map(String::from);
    if agent == "codex" {
        get("thread-id").or_else(|| get("session_id"))
    } else {
        get("session_id")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_argv() {
        let c = AgentCommand {
            cmd: "claude".into(),
            args: vec!["--model".into(), "opus".into()],
            hooks: None,
        };
        let a = launch_argv(
            &SessionKind::Claude,
            &c,
            Path::new("/bin/hive"),
            Path::new("/s.json"),
            Some("abc"),
            false,
        );
        assert_eq!(
            a,
            [
                "claude",
                "--model",
                "opus",
                "--resume",
                "abc",
                "--settings",
                "/s.json"
            ]
        );
    }

    #[test]
    fn codex_argv() {
        let c = AgentCommand {
            cmd: "codex".into(),
            args: vec![],
            hooks: None,
        };
        let a = launch_argv(
            &SessionKind::Codex,
            &c,
            Path::new("/bin/hive"),
            Path::new("/s.json"),
            Some("t1"),
            true,
        );
        assert_eq!(a[..3], ["codex", "resume", "t1"]);
        assert_eq!(a[3], "-c");
        assert!(a[4].starts_with("notify=[\"/bin/hive\",\"notify\""));
        assert_eq!(a.len(), 5 + 2 * CODEX_EVENTS.len());
        assert!(a
            .iter()
            .any(|x| x.starts_with("hooks.SubagentStart=[{hooks=[{type=\"command\"")));
    }

    #[test]
    fn codex_hook_override_is_toml() {
        for arg in codex_hook_overrides(Path::new("/opt/my \"hive\"/hive")) {
            if arg == "-c" {
                continue;
            }
            let (key, value) = arg.split_once('=').unwrap();
            let doc: toml::Value = toml::from_str(&format!("v = {value}")).unwrap();
            let cmd = doc["v"][0]["hooks"][0]["command"].as_str().unwrap();
            let ev = key.strip_prefix("hooks.").unwrap();
            assert!(
                cmd.contains("\"/opt/my \\\"hive\\\"/hive\" notify --agent codex"),
                "{cmd}"
            );
            assert!(cmd.ends_with(HOOK_MARKER) && cmd.contains(ev));
        }
    }

    #[test]
    fn hook_settings_cover_events() {
        let v = claude_hook_settings();
        for ev in CLAUDE_EVENTS {
            let cmd = v["hooks"][ev][0]["hooks"][0]["command"].as_str().unwrap();
            assert!(cmd.contains(HOOK_MARKER) && cmd.contains(ev));
        }
    }

    #[test]
    fn session_ids() {
        assert_eq!(
            agent_session_id("claude", &json!({"session_id":"s"})).as_deref(),
            Some("s")
        );
        assert_eq!(
            agent_session_id("codex", &json!({"thread-id":"t"})).as_deref(),
            Some("t")
        );
        assert_eq!(
            agent_session_id("codex", &json!({"session_id":"t2"})).as_deref(),
            Some("t2")
        );
        assert_eq!(
            agent_session_id("claude", &json!({"session_id":"s","agent_id":"a"})),
            None
        );
    }
}
