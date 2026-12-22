//! Codex activity through the daemon: two named children spawned together,
//! their transcripts on disk, and each child thread running the parent's
//! notify program. A child finishing must not complete the parent, retitle
//! it or move its resume id. Synthetic payloads shaped like Codex's hooks;
//! the "agent" is a `sh -c 'sleep 60'` stand-in.

use std::path::Path;
use std::time::Duration;

use hive_core::activity::{Outcome, SessionActivity};
use hive_core::codec::{read_frame, write_frame};
use hive_core::protocol::*;
use serde_json::json;
use tokio::net::UnixStream;

struct Client {
    stream: UnixStream,
}

impl Client {
    async fn connect() -> Self {
        let sock = hive_core::paths::socket_path();
        for _ in 0..100 {
            if let Ok(stream) = UnixStream::connect(&sock).await {
                return Self { stream };
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no daemon");
    }

    async fn send(&mut self, r: ClientRequest) {
        write_frame(&mut self.stream, &r).await.unwrap();
    }

    async fn until<T>(&mut self, mut f: impl FnMut(&ServerEvent) -> Option<T>) -> T {
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(20), read_frame(&mut self.stream))
                .await
                .expect("timeout")
                .unwrap()
                .expect("eof");
            if let Some(t) = f(&ev) {
                return t;
            }
        }
    }

    async fn codex(&mut self, session: &str, event: &str, payload: serde_json::Value) {
        self.send(ClientRequest::Notify(Notify {
            session: session.into(),
            agent: "codex".into(),
            event: event.into(),
            payload: payload.to_string(),
        }))
        .await;
    }
}

fn sh(dir: &Path, cmd: &str) {
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{cmd}");
}

/// A child's transcript as Codex writes it: a session_meta header first.
fn transcript(dir: &Path, id: &str, path: &str, nickname: &str) -> String {
    let f = dir.join(format!("rollout-2026-12-22T10-00-00-{id}.jsonl"));
    let meta = json!({"timestamp":"2026-12-22T10:00:00Z","type":"session_meta","payload":{
        "id":id,"session_id":"root","timestamp":"2026-12-22T10:00:00Z","cwd":"/w",
        "originator":"codex_cli_rs","cli_version":"0.0.0",
        "source":{"subagent":{"thread_spawn":{"parent_thread_id":"root","depth":1,
            "agent_path":path,"agent_nickname":nickname}}},
        "agent_nickname":nickname,"agent_path":path,"model_provider":"openai"}});
    std::fs::write(&f, format!("{meta}\n")).unwrap();
    f.display().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn codex_children_through_the_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().to_path_buf();
    std::env::set_var("HIVE_HOME", &home);
    std::env::set_var("HIVE_SOCKET", home.join("daemon.sock"));
    std::env::set_var("SHELL", "/bin/sh");
    std::fs::create_dir_all(home.join("config")).unwrap();
    std::fs::write(
        home.join("config/config.toml"),
        r#"
[agents.codex]
cmd = "sh"
args = ["-c", "sleep 60", "fake-codex"]
hooks = true
"#,
    )
    .unwrap();
    let repo = home.join("app");
    std::fs::create_dir_all(&repo).unwrap();
    sh(&repo, "git init -q -b main && git -c user.email=a@b -c user.name=a commit -q --allow-empty -m init");
    let sessions = home.join("codex-sessions");
    std::fs::create_dir_all(&sessions).unwrap();

    let sock = hive_core::paths::socket_path();
    let listener = hive_daemon::server::bind(&sock).unwrap();
    let store = hive_daemon::store::Store::open(&hive_core::paths::db_file()).unwrap();
    let daemon = hive_daemon::daemon::Daemon::new(store, "/bin/echo".into());
    daemon.bootstrap().await.unwrap();
    tokio::spawn(hive_daemon::server::serve(daemon.clone(), listener));

    let mut c = Client::connect().await;
    c.send(ClientRequest::Subscribe).await;
    c.send(ClientRequest::AddProject { path: repo.clone() })
        .await;
    let project = c
        .until(|e| match e {
            ServerEvent::Projects(p) if !p.is_empty() && !p[0].worktrees.is_empty() => {
                Some(p[0].clone())
            }
            _ => None,
        })
        .await;
    c.send(ClientRequest::SpawnSession(SpawnSession {
        project: project.id.clone(),
        worktree: project.worktrees[0].path.clone(),
        kind: SessionKind::Codex,
        cwd: None,
        cols: 80,
        rows: 24,
    }))
    .await;
    let id = c
        .until(|e| match e {
            ServerEvent::Focus { session } => Some(session.clone()),
            _ => None,
        })
        .await;

    c.codex(
        &id,
        "SessionStart",
        json!({"session_id":"root","source":"startup"}),
    )
    .await;
    c.codex(
        &id,
        "UserPromptSubmit",
        json!({"session_id":"root","turn_id":"T1","prompt":"Add product filters"}),
    )
    .await;
    for (call, name) in [("k1", "api_investigation"), ("k2", "web_review")] {
        c.codex(
            &id,
            "PreToolUse",
            json!({"session_id":"root","turn_id":"T1","tool_name":"spawn_agent","tool_use_id":call,
                   "tool_input":{"message":format!("Please do {name}"),"task_name":name}}),
        )
        .await;
    }
    let ta = transcript(&sessions, "thA", "/root/api_investigation", "Ada");
    let tb = transcript(&sessions, "thB", "/root/web_review", "Bo");
    // Children report in before the spawn calls return.
    for (kid, t) in [("thB", &tb), ("thA", &ta)] {
        c.codex(
            &id,
            "SubagentStart",
            json!({"session_id":"root","turn_id":format!("c-{kid}"),"agent_id":kid,
                   "agent_type":"default","transcript_path":t}),
        )
        .await;
    }
    for (call, path) in [
        ("k1", "/root/api_investigation"),
        ("k2", "/root/web_review"),
    ] {
        c.codex(
            &id,
            "PostToolUse",
            json!({"session_id":"root","turn_id":"T1","tool_name":"spawn_agent","tool_use_id":call,
                   "tool_response":json!({"task_name":path,"nickname":null}).to_string()}),
        )
        .await;
    }
    // B finishes; its thread runs the notify program (twice, say).
    c.codex(
        &id,
        "SubagentStop",
        json!({"session_id":"root","turn_id":"c-thB","agent_id":"thB","agent_type":"default",
               "transcript_path":"/elsewhere/parent.jsonl","agent_transcript_path":tb,
               "last_assistant_message":"UI is consistent"}),
    )
    .await;
    for _ in 0..2 {
        c.codex(
            &id,
            "notify",
            json!({"type":"agent-turn-complete","thread-id":"thB","turn-id":"c-thB",
                   "input-messages":["Please do web_review"],"last-assistant-message":"UI is consistent"}),
        )
        .await;
    }
    // The parent is still at work, then carries on in the same turn.
    c.codex(
        &id,
        "PreToolUse",
        json!({"session_id":"root","turn_id":"T1","tool_name":"exec_command","tool_use_id":"e1",
               "tool_input":{"cmd":"cargo test"}}),
    )
    .await;

    let mut info: Option<SessionInfo> = None;
    let act: SessionActivity = c
        .until(|e| {
            match e {
                ServerEvent::SessionUpsert(s) if s.id == id => info = Some(s.clone()),
                ServerEvent::ActivityUpsert { activity, .. }
                    if activity.session == id
                        && activity
                            .current_turn()
                            .is_some_and(|t| t.tools.iter().any(|x| x.label.contains("cargo"))) =>
                {
                    return Some(activity.clone());
                }
                _ => {}
            }
            None
        })
        .await;
    let info = info.expect("session upserts");
    assert_eq!(
        info.title, "Add product filters",
        "a child's prompt never retitles"
    );
    assert_eq!(
        info.agent_session.as_deref(),
        Some("root"),
        "resume id stays the parent's"
    );
    assert_eq!(info.status, Status::Working);

    assert_eq!(act.turns.len(), 1, "{:#?}", act.turns);
    let t = act.current_turn().unwrap();
    assert_eq!(
        (t.id.as_str(), t.outcome, t.result.as_deref()),
        ("T1", Outcome::Running, None)
    );
    assert_eq!(act.nodes.len(), 2, "{:#?}", act.nodes);
    let a = act.node("call:k1").unwrap();
    assert_eq!(a.label.as_deref(), Some("Api investigation"));
    assert_eq!(
        (a.agent_id.as_deref(), a.nickname.as_deref()),
        (Some("thA"), Some("Ada"))
    );
    assert_eq!(a.role, None);
    let b = act.node("call:k2").unwrap();
    assert_eq!(
        (b.agent_id.as_deref(), b.nickname.as_deref()),
        (Some("thB"), Some("Bo"))
    );
    assert_eq!(
        (b.outcome, b.result.as_deref()),
        (Outcome::Complete, Some("UI is consistent"))
    );
    let counts = act.counts("T1", None);
    assert_eq!((counts.complete, counts.running), (1, 1));

    // The parent's own completion still lands.
    c.codex(
        &id,
        "Stop",
        json!({"session_id":"root","turn_id":"T1","last_assistant_message":"Filters added"}),
    )
    .await;
    c.codex(
        &id,
        "notify",
        json!({"type":"agent-turn-complete","thread-id":"root","turn-id":"T1",
               "input-messages":["Add product filters"],"last-assistant-message":"Filters added"}),
    )
    .await;
    let done = c
        .until(|e| match e {
            ServerEvent::SessionUpsert(s) if s.id == id && s.status == Status::Done => {
                Some(s.clone())
            }
            _ => None,
        })
        .await;
    assert_eq!(done.agent_session.as_deref(), Some("root"));

    // Dismissing inbox items is kept by the daemon (and across restarts).
    let at = hive_core::now_ms();
    c.send(ClientRequest::AckActivity {
        session: id.clone(),
        at,
    })
    .await;
    c.until(|e| match e {
        ServerEvent::ActivityUpsert { activity, .. }
            if activity.session == id && activity.acked_at == at =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    daemon.shutdown_all();
    let store = hive_daemon::store::Store::open(&hive_core::paths::db_file()).unwrap();
    let again = hive_daemon::daemon::Daemon::new(store, "/bin/echo".into());
    again.bootstrap().await.unwrap();
    let ServerEvent::Snapshot { activity, .. } = again.snapshot() else {
        panic!()
    };
    let r = activity.iter().find(|x| x.session == id).expect("restored");
    assert_eq!(r.acked_at, at);
    assert_eq!(r.thread.as_deref(), Some("root"));
}
