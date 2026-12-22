//! The activity panel's All scope: an inbox of what needs you across every
//! agent session (decisions, failures, unread completions) and the agent
//! sessions grouped by project and worktree. Selecting either opens that
//! exact session; the daemon's records are only read, never changed,
//! except for an explicit dismissal.

use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEventKind};
use hive_core::activity::{inbox, InboxItem, InboxKind, Outcome};
use hive_core::protocol::{ClientRequest, SessionInfo, Status, ToastLevel};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::activity_panel::{
    ago, dim, fit, key_span, parent_state, section, spread, Scope, MAX_WIDTH, MIN_WIDTH,
};
use crate::app::{App, Mode};
use crate::ui::{GREEN, MAGENTA, RED, SEL_BG};

/// A selectable row in All scope.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Inbox(InboxItem),
    Session(String),
}

impl Target {
    pub fn key(&self) -> String {
        match self {
            Target::Inbox(i) => format!("inbox:{}:{:?}", i.session, i.kind),
            Target::Session(s) => format!("s:{s}"),
        }
    }

    fn session(&self) -> &str {
        match self {
            Target::Inbox(i) => &i.session,
            Target::Session(s) => s,
        }
    }
}

fn kind_span(k: InboxKind) -> Span<'static> {
    match k {
        InboxKind::NeedsYou => Span::styled("◐", Style::default().fg(MAGENTA).bold()),
        InboxKind::Failed => Span::styled("✗", Style::default().fg(RED).bold()),
        InboxKind::Done => Span::styled("✓", Style::default().fg(GREEN).bold()),
    }
}

impl App {
    fn agent_sessions(&self) -> impl Iterator<Item = &SessionInfo> {
        self.sessions.iter().filter(|s| s.kind.is_agent())
    }

    /// Every session's inbox, most pressing first: decisions, then
    /// failures, then completions; newest first within each.
    pub fn inbox_all(&self) -> Vec<InboxItem> {
        let mut items: Vec<InboxItem> = self
            .agent_sessions()
            .flat_map(|s| inbox(s, self.activity.get(&s.id)))
            .collect();
        items.sort_by_key(|i| (i.kind, std::cmp::Reverse(i.at)));
        items
    }

    pub fn inbox_count(&self) -> usize {
        self.agent_sessions()
            .map(|s| inbox(s, self.activity.get(&s.id)).len())
            .sum()
    }

    /// Active or unresolved: working, waiting, unread, running subagents
    /// or anything in its inbox. (`f` shows idle ones too.)
    fn overview_shows(&self, s: &SessionInfo) -> bool {
        if self.act.all_everything {
            return true;
        }
        let a = self.activity.get(&s.id);
        matches!(s.status, Status::Working | Status::Waiting | Status::Done)
            || a.is_some_and(|a| a.nodes.iter().any(|n| n.outcome == Outcome::Running))
            || !inbox(s, a).is_empty()
    }

    /// Sessions in sidebar order, grouped under their project › worktree.
    fn overview_groups(&self) -> Vec<(String, Vec<String>)> {
        let mut out: Vec<(String, Vec<String>)> = vec![];
        for p in &self.projects {
            for w in &p.worktrees {
                let ids: Vec<String> = self
                    .agent_sessions()
                    .filter(|s| s.worktree == w.path && self.overview_shows(s))
                    .map(|s| s.id.clone())
                    .collect();
                if !ids.is_empty() {
                    out.push((format!("{} › {}", p.name, w.label()), ids));
                }
            }
        }
        out
    }

    pub fn overview_targets(&self) -> Vec<Target> {
        let mut out: Vec<Target> = self.inbox_all().into_iter().map(Target::Inbox).collect();
        for (_, ids) in self.overview_groups() {
            out.extend(ids.into_iter().map(Target::Session));
        }
        out
    }

    pub fn overview_selected(&self) -> Option<Target> {
        let t = self.overview_targets();
        self.act
            .all_sel
            .as_ref()
            .and_then(|k| t.iter().find(|x| &x.key() == k))
            .or(t.first())
            .cloned()
    }

    fn overview_move(&mut self, d: isize) {
        let t = self.overview_targets();
        if t.is_empty() {
            return;
        }
        let cur = self.overview_selected().map(|x| x.key());
        let i = cur
            .and_then(|k| t.iter().position(|x| x.key() == k))
            .unwrap_or(0) as isize;
        let next = (i + d).clamp(0, t.len() as isize - 1) as usize;
        self.act.all_sel = Some(t[next].key());
    }

    /// Switch the panel's scope; All shows on any tab once chosen.
    pub fn set_scope(&mut self, scope: Scope) {
        if scope == Scope::Current && self.activity_session().is_none() {
            return self.toast(
                ToastLevel::Info,
                "Current follows agent tabs — open a Claude or Codex session",
            );
        }
        self.act.scope = scope;
        if scope == Scope::All {
            self.act.all_open = true;
        }
        self.ui_dirty = true;
        self.dirty = true;
    }

    /// `I`: open the overview (from anywhere, over Git too); again goes
    /// back to the session view, or closes it where there is none.
    pub fn overview_toggle(&mut self) {
        let showing = self.act.rect.width > 0 && !self.git.visible;
        if showing && self.act.focused && self.act.scope == Scope::All {
            if self.activity_session().is_some() {
                self.act.scope = Scope::Current;
            } else {
                self.act.all_open = false;
                self.act_unfocus();
            }
        } else {
            let docked_space = {
                let main = self.areas.main_full;
                main.width >= self.act.width.clamp(MIN_WIDTH, MAX_WIDTH) + 80
            };
            self.git.visible = false;
            self.git.focused = false;
            self.act.scope = Scope::All;
            self.act.all_open = true;
            self.act.hidden = false;
            self.act.overlay = !docked_space;
            self.act_focus(false);
        }
        self.ui_dirty = true;
        self.dirty = true;
    }

    /// Open the exact session a row is about, and show it in the panel
    /// (on the subagent that needs you, if that's what it is).
    fn overview_open(&mut self, t: &Target) {
        let id = t.session().to_string();
        if self.session(&id).is_none() {
            return;
        }
        self.focus_session(&id);
        self.act.scope = Scope::Current;
        self.act.detail.remove(&id);
        if let Target::Inbox(InboxItem {
            node: Some(node), ..
        }) = t
        {
            self.act.sel.insert(id.clone(), node.clone());
        }
        // Stay in the panel: `o` goes on to the terminal.
        self.act.focused = true;
        self.mode = Mode::Nav;
        self.ui_dirty = true;
    }

    /// `x`: dismiss. Failures are acknowledged in the daemon; a completion
    /// is marked seen. A decision only goes away once it's answered.
    fn overview_dismiss(&mut self, t: &Target) {
        let id = t.session().to_string();
        let items: Vec<InboxItem> = match t {
            Target::Inbox(i) => vec![i.clone()],
            Target::Session(s) => self
                .session(s)
                .map(|info| inbox(info, self.activity.get(s)))
                .unwrap_or_default(),
        };
        if items.is_empty() {
            return;
        }
        let mut dismissed = false;
        for i in &items {
            match i.kind {
                InboxKind::Failed => {
                    self.send(ClientRequest::AckActivity {
                        session: id.clone(),
                        at: i.at,
                    });
                    dismissed = true;
                }
                InboxKind::Done => {
                    self.send(ClientRequest::MarkSeen {
                        session: id.clone(),
                    });
                    dismissed = true;
                }
                InboxKind::NeedsYou => {}
            }
        }
        if !dismissed {
            self.toast(
                ToastLevel::Info,
                "answer it in its terminal: ⏎ opens the session, then o",
            );
        }
    }

    /// Keys in All scope. False: not ours (the common panel keys apply).
    pub fn overview_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.overview_move(1),
            KeyCode::Char('k') | KeyCode::Up => self.overview_move(-1),
            KeyCode::Home => self.overview_move(-10_000),
            KeyCode::End | KeyCode::Char('G') => self.overview_move(10_000),
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => {
                if let Some(t) = self.overview_selected() {
                    self.overview_open(&t);
                }
            }
            KeyCode::Char('x') => {
                if let Some(t) = self.overview_selected() {
                    self.overview_dismiss(&t);
                }
            }
            KeyCode::Char('f') => {
                self.act.all_everything = !self.act.all_everything;
            }
            KeyCode::Char('v') => {
                if self.activity_session().is_some() {
                    self.act.scope = Scope::Current;
                } else {
                    self.toast(
                        ToastLevel::Info,
                        "Current follows agent tabs — open a Claude or Codex session",
                    );
                }
            }
            KeyCode::Char('I') => self.overview_toggle(),
            KeyCode::Esc | KeyCode::Char('h') | KeyCode::Left | KeyCode::Tab => {
                if self.activity_session().is_none() {
                    // Nothing to fall back to here: close it.
                    self.act.all_open = false;
                }
                self.act_unfocus();
            }
            _ => return false,
        }
        true
    }

    pub fn overview_mouse(&mut self, kind: MouseEventKind, row: u16) {
        let t = self.overview_targets();
        match kind {
            MouseEventKind::ScrollUp => self.overview_move(-1),
            MouseEventKind::ScrollDown => self.overview_move(1),
            MouseEventKind::Down(MouseButton::Left) => {
                if !self.act.focused {
                    self.act_focus(true);
                }
                let hit = self
                    .act
                    .row_hits
                    .iter()
                    .find(|(y, _)| *y == row)
                    .map(|(_, k)| k.clone());
                let Some(k) = hit else { return };
                if self.act.all_sel.as_deref() == Some(k.as_str())
                    || (self.act.all_sel.is_none()
                        && t.first().map(|x| x.key()).as_deref() == Some(k.as_str()))
                {
                    if let Some(x) = t.into_iter().find(|x| x.key() == k) {
                        self.overview_open(&x);
                    }
                } else {
                    self.act.all_sel = Some(k);
                }
            }
            _ => {}
        }
    }
}

fn session_title(s: &SessionInfo) -> String {
    if s.title.is_empty() {
        s.kind.label()
    } else {
        s.title.clone()
    }
}

/// All-scope lines; those carrying a key are selectable.
fn lines(app: &App, w: usize) -> Vec<(Line<'static>, Option<String>)> {
    let mut out: Vec<(Line<'static>, Option<String>)> = vec![];
    let items = app.inbox_all();
    out.push((
        spread(
            vec![section("INBOX").spans[0].clone()],
            dim(if items.is_empty() {
                String::new()
            } else {
                items.len().to_string()
            }),
            w,
        ),
        None,
    ));
    if items.is_empty() {
        out.push((Line::from(dim("Nothing needs you")), None));
    }
    let now = hive_core::now_ms();
    for i in &items {
        let key = Target::Inbox(i.clone()).key();
        let title = app
            .session(&i.session)
            .map(session_title)
            .unwrap_or_default();
        out.push((
            spread(
                vec![kind_span(i.kind), Span::raw(" "), Span::raw(title)],
                dim(ago(now - i.at)),
                w,
            ),
            Some(key.clone()),
        ));
        out.push((
            Line::from(vec![
                Span::raw("  "),
                dim(fit(&i.text, w.saturating_sub(2))),
            ]),
            Some(key),
        ));
    }
    out.push((Line::from(""), None));
    out.push((
        spread(
            vec![section("AGENTS").spans[0].clone()],
            dim(if app.act.all_everything {
                "all · f active"
            } else {
                "active · f all"
            }),
            w,
        ),
        None,
    ));
    let groups = app.overview_groups();
    if groups.is_empty() {
        out.push((
            Line::from(dim(if app.act.all_everything {
                "No agent sessions"
            } else {
                "No agent is active"
            })),
            None,
        ));
    }
    for (label, ids) in groups {
        out.push((Line::from(dim(fit(&label, w))), None));
        for id in ids {
            let Some(s) = app.session(&id) else { continue };
            let key = Target::Session(id.clone()).key();
            let a = app.activity.get(&id);
            let turn = a.and_then(|a| a.current_turn());
            let counts = match (a, turn) {
                (Some(a), Some(t)) => {
                    let c = a.counts(&t.id, None);
                    let total = c.complete + c.failed + c.cancelled + c.running + c.unconfirmed;
                    (total > 0).then(|| format!("{}/{} ", c.complete, total))
                }
                _ => None,
            };
            let seen = a
                .and_then(|a| a.last_event_at)
                .map(|t| ago(now - t))
                .unwrap_or_default();
            let right = format!("{}{seen}", counts.unwrap_or_default());
            out.push((
                spread(
                    vec![
                        Span::raw("  "),
                        crate::ui::status_span(s.status, s.alive, false, app.tick),
                        Span::raw(" "),
                        Span::raw(session_title(s)),
                    ],
                    dim(right),
                    w,
                ),
                Some(key.clone()),
            ));
            let state = match (a, turn) {
                (Some(a), Some(t)) => parent_state(a, t, app.tick).1,
                _ if !s.alive => "Exited".into(),
                _ => "No turn yet".into(),
            };
            out.push((
                Line::from(vec![
                    Span::raw("    "),
                    dim(fit(
                        &format!("{} · {state}", s.kind.label()),
                        w.saturating_sub(4),
                    )),
                ]),
                Some(key),
            ));
        }
    }
    out
}

pub fn draw(f: &mut Frame, app: &mut App, body: Rect, inner: Rect, focused: bool) {
    let w = body.width as usize;
    let all = lines(app, w);
    let sel = app.overview_selected().map(|t| t.key());
    // Keep the selection in view.
    let h = body.height as usize;
    let first_sel = all
        .iter()
        .position(|(_, k)| k.is_some() && *k == sel)
        .unwrap_or(0);
    let last_sel = all
        .iter()
        .rposition(|(_, k)| k.is_some() && *k == sel)
        .unwrap_or(0);
    let mut scroll = app.act.all_scroll.min(all.len().saturating_sub(h));
    if first_sel < scroll {
        scroll = first_sel;
    } else if last_sel >= scroll + h {
        scroll = last_sel + 1 - h;
    }
    app.act.all_scroll = scroll;
    for (i, (line, key)) in all.into_iter().skip(scroll).take(h).enumerate() {
        let y = body.y + i as u16;
        let selected = key.is_some() && key == sel;
        let style = if selected {
            let s = Style::default().bg(SEL_BG);
            if focused {
                s.add_modifier(Modifier::BOLD)
            } else {
                s
            }
        } else {
            Style::default()
        };
        f.render_widget(
            Paragraph::new(line).style(style),
            Rect {
                y,
                height: 1,
                ..body
            },
        );
        if let Some(k) = key {
            app.act.row_hits.push((y, k));
        }
    }
    let hints = if focused {
        Line::from(vec![
            key_span("⏎"),
            dim(" open  "),
            key_span("x"),
            dim(" dismiss  "),
            key_span("v"),
            dim(" current  "),
            key_span("esc"),
            dim(" back"),
        ])
    } else {
        Line::from(vec![
            key_span("I"),
            dim(" focus  "),
            key_span("g"),
            dim(" git"),
        ])
    };
    f.render_widget(
        Paragraph::new(hints),
        Rect {
            y: inner.y + inner.height - 1,
            height: 1,
            ..inner
        },
    );
}
