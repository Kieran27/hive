//! Agent hook events → session status.

use hive_core::protocol::Status;
use serde_json::Value;

#[derive(Debug, Default, PartialEq)]
pub struct HookUpdate {
    pub status: Option<Status>,
    pub agent_session: Option<String>,
    pub prompt: Option<String>,
}

pub fn interpret(agent: &str, event: &str, payload: &Value, current: Status) -> HookUpdate {
    let agent_session = hive_core::agents::agent_session_id(agent, payload);
    let mut u = HookUpdate {
        agent_session,
        ..Default::default()
    };
    if event == "notify" {
        // Codex's legacy notify program: only turn completion.
        if payload.get("type").and_then(Value::as_str) == Some("agent-turn-complete") {
            u.status = Some(Status::Done);
            u.prompt = payload
                .get("input-messages")
                .and_then(Value::as_array)
                .and_then(|a| a.last())
                .and_then(Value::as_str)
                .map(String::from);
        }
        return u;
    }
    // Inside a subagent: the session isn't "done" or "working" because of
    // it. Only an explicit ask from the child needs you; its next step
    // after one means the ask was answered.
    if payload.get("agent_id").is_some_and(|v| !v.is_null()) {
        u.status = match event {
            "PermissionRequest" => Some(Status::Waiting),
            "Notification" if needs_you(payload) => Some(Status::Waiting),
            "PreToolUse" | "PostToolUse" | "PostToolUseFailure" | "SubagentStop"
                if current == Status::Waiting =>
            {
                Some(Status::Working)
            }
            _ => None,
        };
        return u;
    }
    u.status = match event {
        "SessionStart" if current != Status::Working => Some(Status::Idle),
        "UserPromptSubmit" => {
            // Claude's own wake-up after a background task isn't a prompt
            // you typed: keep the title and resume prompt as they are.
            u.prompt = payload
                .get("prompt")
                .and_then(Value::as_str)
                .filter(|p| crate::activity::wake_up(p).is_none())
                .map(String::from);
            Some(Status::Working)
        }
        "PreToolUse" | "PostToolUse" | "PostToolUseFailure" => Some(Status::Working),
        "PermissionRequest" => Some(Status::Waiting),
        "Notification" => {
            let kind = payload
                .get("notification_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            let msg = payload.get("message").and_then(Value::as_str).unwrap_or("");
            let idle = kind == "idle_prompt" || msg.contains("waiting for your input");
            if idle && current == Status::Done {
                None
            } else if kind.is_empty() || idle || needs_you(payload) {
                Some(Status::Waiting)
            } else {
                // agent_completed, auth_success, quota…: informational.
                None
            }
        }
        "Stop" => Some(Status::Done),
        "Interrupt" => Some(Status::Idle),
        "SessionEnd" => Some(Status::Idle),
        _ => None,
    };
    u
}

/// A notification that asks the user for something.
fn needs_you(payload: &Value) -> bool {
    matches!(
        payload.get("notification_type").and_then(Value::as_str),
        Some("permission_prompt" | "elicitation_dialog" | "agent_needs_input")
    )
}

/// A keypress that interrupts an agent's turn: Esc or Ctrl-C, legacy or
/// kitty-encoded. Neither agent fires a hook when the user cancels.
pub fn is_interrupt(data: &[u8]) -> bool {
    matches!(
        data,
        b"\x1b"
            | b"\x03"
            | b"\x1b[27u"
            | b"\x1b[27;1u"
            | b"\x1b[27;1:1u"
            | b"\x1b[99;5u"
            | b"\x1b[99;5:1u"
    )
}

/// A one-line title from a prompt.
pub fn title_from_prompt(prompt: &str) -> String {
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut t: String = line.chars().take(48).collect();
    if line.chars().count() > 48 {
        t.push('…');
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_flow() {
        let u = interpret(
            "claude",
            "UserPromptSubmit",
            &json!({"session_id":"s","prompt":"fix it"}),
            Status::Idle,
        );
        assert_eq!(u.status, Some(Status::Working));
        assert_eq!(u.agent_session.as_deref(), Some("s"));
        assert_eq!(u.prompt.as_deref(), Some("fix it"));
        assert_eq!(
            interpret(
                "claude",
                "Notification",
                &json!({"message":"Claude needs your permission to use Bash"}),
                Status::Working
            )
            .status,
            Some(Status::Waiting)
        );
        assert_eq!(
            interpret("claude", "PostToolUse", &json!({}), Status::Waiting).status,
            Some(Status::Working)
        );
        assert_eq!(
            interpret("claude", "Stop", &json!({}), Status::Working).status,
            Some(Status::Done)
        );
        // Idle reminder after finishing doesn't downgrade "done".
        assert_eq!(
            interpret(
                "claude",
                "Notification",
                &json!({"notification_type":"idle_prompt"}),
                Status::Done
            )
            .status,
            None
        );
    }

    #[test]
    fn subagent_events_and_informational_notifications() {
        // A child working, starting or stopping never makes the session
        // "waiting for you" or "done".
        for ev in ["SubagentStart", "SubagentStop", "PreToolUse", "PostToolUse"] {
            let u = interpret("claude", ev, &json!({"agent_id":"a"}), Status::Working);
            assert_eq!(u.status, None, "{ev}");
        }
        let ask = interpret(
            "claude",
            "PermissionRequest",
            &json!({"agent_id":"a"}),
            Status::Working,
        );
        assert_eq!(ask.status, Some(Status::Waiting));
        let answered = interpret(
            "claude",
            "PostToolUse",
            &json!({"agent_id":"a"}),
            Status::Waiting,
        );
        assert_eq!(answered.status, Some(Status::Working));
        let bg_done = interpret(
            "claude",
            "Notification",
            &json!({"notification_type":"agent_completed","message":"Agent finished"}),
            Status::Done,
        );
        assert_eq!(bg_done.status, None);
        // Codex hooks map like claude's.
        let u = interpret(
            "codex",
            "UserPromptSubmit",
            &json!({"session_id":"th","prompt":"go"}),
            Status::Idle,
        );
        assert_eq!(u.status, Some(Status::Working));
        assert_eq!(u.agent_session.as_deref(), Some("th"));
        assert_eq!(
            interpret("codex", "Interrupt", &json!({}), Status::Working).status,
            Some(Status::Idle)
        );
    }

    #[test]
    fn task_notification_is_not_a_prompt() {
        let u = interpret(
            "claude",
            "UserPromptSubmit",
            &json!({"session_id":"s","prompt":"<task-notification>\n<task-id>a</task-id>"}),
            Status::Done,
        );
        assert_eq!(u.status, Some(Status::Working));
        assert_eq!(u.prompt, None);
        let u = interpret(
            "claude",
            "UserPromptSubmit",
            &json!({"session_id":"s","prompt":"<agent-message from=\"a1\">hi</agent-message>"}),
            Status::Done,
        );
        assert_eq!(u.prompt, None);
    }

    #[test]
    fn codex_turn_complete() {
        let u = interpret(
            "codex",
            "notify",
            &json!({"type":"agent-turn-complete","thread-id":"t","input-messages":["a","b"]}),
            Status::Working,
        );
        assert_eq!(u.status, Some(Status::Done));
        assert_eq!(u.agent_session.as_deref(), Some("t"));
        assert_eq!(u.prompt.as_deref(), Some("b"));
    }

    #[test]
    fn interrupts() {
        assert!(is_interrupt(b"\x1b"));
        assert!(is_interrupt(b"\x03"));
        assert!(is_interrupt(b"\x1b[27u"));
        assert!(!is_interrupt(b"\x1b[A"));
        assert!(!is_interrupt(b"\x1b[27;5u"));
        assert!(!is_interrupt(b"q"));
    }

    #[test]
    fn titles() {
        assert_eq!(title_from_prompt("\n  hello world\nmore"), "hello world");
        assert_eq!(title_from_prompt(&"x".repeat(60)).chars().count(), 49);
    }
}
