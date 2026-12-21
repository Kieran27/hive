#!/bin/sh
# Synthetic activity for the activity panel, so it can be checked without
# running a real agent. Every label starts with "[demo]" so it can't be
# mistaken for live work. It replays hook payloads shaped like Claude
# Code's through `hive notify`, exactly as the hooks would.
#
# Use a throwaway hive so no real session is touched:
#
#   export HIVE_HOME=$(mktemp -d); unset HIVE_SOCKET HIVE_SESSION_ID
#   mkdir -p $HIVE_HOME/config && printf '[agents.claude]\ncmd = "sh"\nargs = ["-c", "sleep 3600", "demo"]\n' > $HIVE_HOME/config/config.toml
#   hive add /path/to/any/git/repo
#   hive        # press c on the worktree for a stand-in "claude" tab, then q
#   examples/activity-demo.sh "$(hive list --json | jq -r '.. | objects | select(.kind? == "claude") | .id' | head -1)"
#   hive        # the panel shows the demo tree
set -eu
session=${1:?usage: activity-demo.sh <hive-session-id> [hive-binary]}
hive=${2:-hive}

ev() {
    printf '%s' "$2" | HIVE_SESSION_ID=$session "$hive" notify --agent claude --event "$1"
    sleep 0.15
}
spawn() { # call agent label
    ev PreToolUse "{\"session_id\":\"demo\",\"tool_name\":\"Agent\",\"tool_use_id\":\"$1\",\"tool_input\":{\"description\":\"[demo] $3\",\"prompt\":\"[demo] Synthetic assignment: $3.\",\"subagent_type\":\"general-purpose\"}}"
    ev PostToolUse "{\"session_id\":\"demo\",\"tool_name\":\"Agent\",\"tool_use_id\":\"$1\",\"tool_response\":{\"status\":\"async_launched\",\"agentId\":\"$2\"}}"
    ev SubagentStart "{\"session_id\":\"demo\",\"agent_id\":\"$2\",\"agent_type\":\"general-purpose\"}"
}
tool() { # agent tool_use_id file
    ev PreToolUse "{\"session_id\":\"demo\",\"agent_id\":\"$1\",\"agent_type\":\"general-purpose\",\"tool_name\":\"Read\",\"tool_use_id\":\"$2\",\"tool_input\":{\"file_path\":\"/demo/$3\"}}"
}
finish() { # agent message
    ev SubagentStop "{\"session_id\":\"demo\",\"agent_id\":\"$1\",\"agent_type\":\"general-purpose\",\"last_assistant_message\":\"[demo] $2\"}"
}

ev SessionStart '{"session_id":"demo","source":"startup"}'
ev UserPromptSubmit '{"session_id":"demo","prompt_id":"demo-1","prompt":"[demo] Add product filters"}'
spawn c1 d1 "API investigation"
spawn c2 d2 "Web implementation"
spawn c3 d3 "Mobile implementation"
spawn c4 d4 "Regression review"
spawn c5 d5 "Verification"
tool d1 r1 api/filters.rs
finish d1 "The API already supports filter params."
tool d2 r2 web/Filters.tsx
finish d2 "Web filters done; 4 files changed."
tool d3 r3 mobile/Filters.tsx
finish d3 "Mobile filters done."
tool d4 r4 web/filterState.ts
# Verification is interrupted, then retried: totals stay at five.
ev PostToolUseFailure '{"session_id":"demo","tool_name":"Agent","tool_use_id":"c5","error":"interrupted","is_interrupt":true}'
spawn c6 d6 "Verification"
ev PreToolUse '{"session_id":"demo","agent_id":"d6","agent_type":"general-purpose","tool_name":"Bash","tool_use_id":"b1","tool_input":{"command":"npm run typecheck","description":"[demo] Typecheck"}}'
# A failed command the agent recovers from: logged, not a task failure.
ev PostToolUseFailure '{"session_id":"demo","agent_id":"d6","agent_type":"general-purpose","tool_name":"Bash","tool_use_id":"b1","tool_input":{"command":"npm run typecheck"},"error":"exit 2"}'
ev PreToolUse '{"session_id":"demo","agent_id":"d6","agent_type":"general-purpose","tool_name":"Bash","tool_use_id":"b2","tool_input":{"command":"npm run typecheck","description":"[demo] Typecheck again"}}'
# The main agent waits on its children; then a child asks for permission.
ev PreToolUse '{"session_id":"demo","tool_name":"TaskOutput","tool_use_id":"w1","tool_input":{}}'
ev PermissionRequest '{"session_id":"demo","agent_id":"d4","agent_type":"general-purpose","tool_name":"Bash","tool_input":{"command":"git stash","description":"[demo] Stash local changes"}}'
echo "demo events sent to $session"
