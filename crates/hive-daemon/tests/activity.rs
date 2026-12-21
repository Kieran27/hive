//! Agent activity end to end: hook deliveries for two agent sessions in the
//! same worktree, coalesced upserts, reconnect snapshots and a daemon
//! restart. The "agents" are `sh -c 'sleep 60'` stand-ins and every event
//! is a synthetic payload shaped like the providers' hooks.

use std::path::Path;
use std::time::Duration;

use hive_core::activity::{Outcome, SessionActivity};
use hive_core::codec::{read_frame, write_frame};
use hive_core::protocol::*;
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

    async fn next(&mut self) -> ServerEvent {
        tokio::time::timeout(Duration::from_secs(20), read_frame(&mut self.stream))
            .await
            .expect("timeout")
            .unwrap()
            .expect("eof")
    }

    async fn until<T>(&mut self, mut f: impl FnMut(&ServerEvent) -> Option<T>) -> T {
        loop {
            let ev = self.next().await;
            if let Some(t) = f(&ev) {
                return t;
            }
        }
    }

    async fn hook(&mut self, session: &str, event: &str, payload: serde_json::Value) {
        self.send(ClientRequest::Notify(Notify {
            session: session.into(),
            agent: "claude".into(),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn activity_flow() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().to_path_buf();
    std::env::set_var("HIVE_HOME", &home);
    std::env::set_var("HIVE_SOCKET", home.join("daemon.sock"));
    std::env::set_var("SHELL", "/bin/sh");
    std::fs::create_dir_all(home.join("config")).unwrap();
    std::fs::write(
        home.join("config/config.toml"),
        r#"
[agents.claude]
cmd = "sh"
args = ["-c", "sleep 60", "fake-claude"]
"#,
    )
    .unwrap();
    let repo = home.join("app");
    std::fs::create_dir_all(&repo).unwrap();
    sh(&repo, "git init -q -b main && git -c user.email=a@b -c user.name=a commit -q --allow-empty -m init");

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
    let wt = project.worktrees[0].path.clone();

    // Two Claude sessions in the same worktree.
    let mut ids = vec![];
    for _ in 0..2 {
        c.send(ClientRequest::SpawnSession(SpawnSession {
            project: project.id.clone(),
            worktree: wt.clone(),
            kind: SessionKind::Claude,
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
        ids.push(id);
    }
    let (a, b) = (ids[0].clone(), ids[1].clone());

    // A delegates two children; B just works. A burst of events.
    c.hook(
        &a,
        "SessionStart",
        serde_json::json!({"session_id":"SA","source":"startup"}),
    )
    .await;
    c.hook(
        &b,
        "SessionStart",
        serde_json::json!({"session_id":"SB","source":"startup"}),
    )
    .await;
    c.hook(
        &a,
        "UserPromptSubmit",
        serde_json::json!({"session_id":"SA","prompt":"split the work","prompt_id":"pa"}),
    )
    .await;
    c.hook(
        &b,
        "UserPromptSubmit",
        serde_json::json!({"session_id":"SB","prompt":"something else","prompt_id":"pb"}),
    )
    .await;
    for (call, agent, desc) in [("c1", "x1", "Investigate API"), ("c2", "x2", "Write tests")] {
        c.hook(
            &a,
            "PreToolUse",
            serde_json::json!({"session_id":"SA","tool_name":"Agent","tool_use_id":call,
            "tool_input":{"description":desc,"prompt":"…","subagent_type":"general-purpose"}}),
        )
        .await;
        c.hook(
            &a,
            "SubagentStart",
            serde_json::json!({"session_id":"SA","agent_id":agent,"agent_type":"general-purpose"}),
        )
        .await;
    }
    c.hook(&a, "SubagentStop", serde_json::json!({"session_id":"SA","agent_id":"x1","agent_type":"general-purpose","last_assistant_message":"API looks fine"})).await;
    // Waiting on children is not "needs you".
    let mut last_a: Option<SessionActivity> = None;
    let mut b_nodes = 0;
    c.until(|e| {
        match e {
            ServerEvent::ActivityUpsert { activity, .. } if activity.session == b => {
                b_nodes = b_nodes.max(activity.nodes.len());
            }
            ServerEvent::ActivityUpsert { activity, .. } if activity.session == a => {
                assert!(activity.history.is_empty(), "upserts carry only deltas");
                last_a = Some(activity.clone());
            }
            ServerEvent::SessionUpsert(s) if s.id == a => {
                assert_ne!(s.status, Status::Waiting, "children never mean 'needs you'");
            }
            _ => {}
        }
        last_a
            .as_ref()
            .filter(|x| x.nodes.iter().any(|n| n.outcome == Outcome::Complete))
            .map(|_| ())
    })
    .await;
    let act_a = last_a.unwrap();
    let turn = act_a.current_turn().unwrap().id.clone();
    let counts = act_a.counts(&turn, None);
    assert_eq!((counts.complete, counts.running), (1, 1));
    assert_eq!(
        act_a.node("call:c1").unwrap().label.as_deref(),
        Some("Investigate API")
    );
    assert_eq!(b_nodes, 0, "B never sees A's children");

    // A child permission request is real attention, owned by the parent.
    c.hook(&a, "PermissionRequest", serde_json::json!({"session_id":"SA","agent_id":"x2","tool_name":"Bash","tool_input":{"command":"npm test"}})).await;
    c.until(|e| match e {
        ServerEvent::SessionUpsert(s) if s.id == a && s.status == Status::Waiting => Some(()),
        _ => None,
    })
    .await;

    // Reconnect: the snapshot holds the bounded history once.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let mut c2 = Client::connect().await;
    c2.send(ClientRequest::Subscribe).await;
    let snap = c2
        .until(|e| match e {
            ServerEvent::Snapshot { activity, .. } => Some(activity.clone()),
            _ => None,
        })
        .await;
    let sa = snap.iter().find(|x| x.session == a).unwrap();
    let sb = snap.iter().find(|x| x.session == b).unwrap();
    assert!(sb.nodes.is_empty());
    let started: Vec<_> = sa
        .history
        .iter()
        .filter(|e| e.text.starts_with("Delegated"))
        .collect();
    assert_eq!(started.len(), 2, "{:?}", sa.history);
    assert!(sa.attention.is_some());

    // The agent exits: its running child is unconfirmed, never complete.
    c.send(ClientRequest::KillSession { session: a.clone() })
        .await;
    let gone = c
        .until(|e| match e {
            ServerEvent::ActivityUpsert { activity, .. }
                if activity.session == a
                    && activity.node("call:c2").map(|n| n.outcome)
                        == Some(Outcome::Unconfirmed) =>
            {
                Some(activity.clone())
            }
            _ => None,
        })
        .await;
    assert_eq!(gone.node("call:c1").unwrap().outcome, Outcome::Complete);
    assert!(gone.attention.is_none());

    // Daemon restart (same db): A comes back resumable with its activity
    // restored and unconfirmed, nothing duplicated.
    tokio::time::sleep(Duration::from_millis(400)).await;
    daemon.shutdown_all();
    let store = hive_daemon::store::Store::open(&hive_core::paths::db_file()).unwrap();
    let again = hive_daemon::daemon::Daemon::new(store, "/bin/echo".into());
    again.bootstrap().await.unwrap();
    let ServerEvent::Snapshot { activity, .. } = again.snapshot() else {
        panic!()
    };
    let ra = activity.iter().find(|x| x.session == a).expect("restored");
    assert!(ra.restored);
    assert_eq!(ra.node("call:c2").unwrap().outcome, Outcome::Unconfirmed);
    assert_eq!(ra.node("call:c1").unwrap().outcome, Outcome::Complete);
    assert_eq!(
        ra.history
            .iter()
            .filter(|e| e.text.starts_with("Delegated"))
            .count(),
        2
    );
}
