//! The activity panel: what the selected agent session is doing, the
//! subagents it delegated to and anything it needs from you. It follows the
//! active tab, never takes focus on its own and never sends keys anywhere;
//! the daemon builds the data (`hive_core::activity`).
//!
//! Wide screens dock it on the right; narrow ones open it over the terminal
//! with `i` (so the terminal is never squeezed). `g` swaps in source
//! control, and closing that brings the activity back.

use std::collections::{HashMap, HashSet};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use hive_core::activity::*;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, Mode};
use crate::overlay::Overlay;
use crate::ui::{ACCENT, BLUE, DIM, GREEN, MAGENTA, RED, SEL_BG, SPINNER};

/// Columns the terminal keeps before the panel docks beside it.
const MIN_TERM_COLS: u16 = 80;
pub const MIN_WIDTH: u16 = 34;
pub const MAX_WIDTH: u16 = 72;
/// Activity older than this reads as "quiet".
const QUIET_MS: i64 = 60_000;
pub const PARENT: &str = "@parent";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelTab {
    /// The selected agent session.
    Activity,
    /// Every agent session, with the inbox.
    All,
    Git,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Scope {
    #[default]
    Current,
    All,
}

#[derive(Debug, Default)]
pub struct ActivityPanel {
    /// Hidden by the user with `i` (persisted).
    pub hidden: bool,
    pub focused: bool,
    /// Narrow screens: shown over the terminal until closed.
    pub overlay: bool,
    pub width: u16,
    pub rect: Rect,
    /// Row hit areas from the last draw: (y, key).
    pub row_hits: Vec<(u16, String)>,
    /// `Activity` / `Git` in either panel's title.
    pub tab_hits: Vec<(Rect, PanelTab)>,
    /// Selected row per session, by stable key.
    pub(crate) sel: HashMap<String, String>,
    /// Collapsed tasks (their subtasks hidden).
    pub collapsed: HashSet<String>,
    /// Viewed turn per session (absent = the current one).
    turn: HashMap<String, String>,
    /// Row being inspected, per session.
    pub(crate) detail: HashMap<String, String>,
    pub detail_scroll: u16,
    /// Focus came from TERM mode (by a click); Esc goes back there.
    return_to_term: bool,
    /// Current session or all of them.
    pub scope: Scope,
    /// All scope was opened explicitly, so it shows on any tab.
    pub all_open: bool,
    /// All scope lists idle sessions too (default: active / unresolved).
    pub all_everything: bool,
    /// Selected row in All scope, by stable key.
    pub(crate) all_sel: Option<String>,
    pub(crate) all_scroll: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RowItem {
    pub key: String,
    pub depth: usize,
}

/// Width-aware truncation with `…`.
pub fn fit(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw + 1 > width {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

/// Greedy word wrap on display width.
pub fn wrap(s: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        let word = fit(word, width);
        let need = if cur.is_empty() {
            word.width()
        } else {
            cur.width() + 1 + word.width()
        };
        if need > width && !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(&word);
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// `45s`, `12m34s`, `1h02m`.
pub fn dur(ms: i64) -> String {
    let s = (ms.max(0) / 1000) as u64;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
    }
}

/// `12s`, `4m`, `2h`.
pub fn ago(ms: i64) -> String {
    let s = (ms.max(0) / 1000) as u64;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        _ => format!("{}h", s / 3600),
    }
}

/// Local wall-clock `HH:MM` (or `HH:MM:SS`).
pub fn clock(at_ms: i64, secs: bool) -> String {
    let t = (at_ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r writes only into `tm`.
    let ok = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
    if !ok {
        return "--:--".into();
    }
    if secs {
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    } else {
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

fn outcome_span(o: Outcome, tick: u64) -> Span<'static> {
    match o {
        Outcome::Running => Span::styled(
            SPINNER[(tick as usize) % SPINNER.len()],
            Style::default().fg(BLUE),
        ),
        Outcome::Complete => Span::styled("✓", Style::default().fg(GREEN).bold()),
        Outcome::Failed => Span::styled("✗", Style::default().fg(RED).bold()),
        Outcome::Cancelled => Span::styled("⊘", Style::default().fg(ACCENT)),
        Outcome::Unconfirmed => Span::styled("?", Style::default().fg(DIM).bold()),
    }
}

fn outcome_word(o: Outcome) -> &'static str {
    match o {
        Outcome::Running => "running",
        Outcome::Complete => "complete",
        Outcome::Failed => "failed",
        Outcome::Cancelled => "cancelled",
        Outcome::Unconfirmed => "unconfirmed (no longer observed)",
    }
}

/// The parent's state line: (symbol, text).
pub fn parent_state(a: &SessionActivity, turn: &Turn, tick: u64) -> (Span<'static>, String) {
    let c = a.counts(&turn.id, None);
    let agents = |n: usize| format!("{n} agent{}", if n == 1 { "" } else { "s" });
    match turn.outcome {
        Outcome::Running => {
            if a.attention.is_some() {
                return (
                    Span::styled("◐", Style::default().fg(MAGENTA).bold()),
                    "Needs you".into(),
                );
            }
            // "Waiting" only with evidence: an open spawn / wait call.
            let blocked = turn
                .tools
                .iter()
                .any(|t| matches!(t.verb, Verb::Delegating | Verb::Waiting));
            let text = if blocked && c.running > 0 {
                format!("Waiting for {}", agents(c.running))
            } else if c.running > 0 {
                format!("Working · {} active", agents(c.running))
            } else if turn.estimated {
                "Working (est. from your input)".into()
            } else {
                "Working".into()
            };
            (outcome_span(Outcome::Running, tick), text)
        }
        Outcome::Complete if c.running > 0 => (
            outcome_span(Outcome::Complete, tick),
            format!("Turn ended · {} still running", agents(c.running)),
        ),
        Outcome::Complete => (
            outcome_span(Outcome::Complete, tick),
            "Turn complete".into(),
        ),
        Outcome::Cancelled => (outcome_span(Outcome::Cancelled, tick), "Interrupted".into()),
        Outcome::Failed => (outcome_span(Outcome::Failed, tick), "Turn failed".into()),
        Outcome::Unconfirmed => (
            outcome_span(Outcome::Unconfirmed, tick),
            "Unconfirmed · no longer observed".into(),
        ),
    }
}

impl ActivityPanel {
    pub fn new(width: u16) -> Self {
        Self {
            width: width.clamp(MIN_WIDTH, MAX_WIDTH),
            ..Default::default()
        }
    }

    /// Where the panel goes in `main`: docked (and how much it takes), or
    /// as an overlay, or not at all.
    pub fn place(&self, main: Rect, wanted: bool) -> (Option<Rect>, bool) {
        if !wanted {
            return (None, false);
        }
        let w = self.width.clamp(MIN_WIDTH, MAX_WIDTH);
        if !self.hidden && main.width >= w + MIN_TERM_COLS {
            let r = Rect {
                x: main.x + main.width - w,
                width: w,
                ..main
            };
            return (Some(r), true);
        }
        if self.overlay {
            let w = w.min(main.width);
            let r = Rect {
                x: main.x + main.width - w,
                width: w,
                ..main
            };
            return (Some(r), false);
        }
        (None, false)
    }

    pub fn turn_view(&self, session: &str) -> Option<&String> {
        self.turn.get(session)
    }

    pub fn detail_of(&self, session: &str) -> Option<&String> {
        self.detail.get(session)
    }
}

/// The turn the panel shows for `a`: the chosen one, else the current one.
pub fn viewed_turn<'a>(panel: &ActivityPanel, a: &'a SessionActivity) -> Option<&'a Turn> {
    panel
        .turn_view(&a.session)
        .and_then(|id| a.turn(id))
        .or_else(|| a.current_turn())
}

/// Selectable rows: the main agent, then its subagents depth-first.
pub fn rows(panel: &ActivityPanel, a: &SessionActivity) -> Vec<RowItem> {
    let mut out = vec![RowItem {
        key: PARENT.into(),
        depth: 0,
    }];
    let Some(turn) = viewed_turn(panel, a) else {
        return out;
    };
    fn walk(
        panel: &ActivityPanel,
        a: &SessionActivity,
        nodes: Vec<&TaskNode>,
        depth: usize,
        out: &mut Vec<RowItem>,
    ) {
        for n in nodes {
            out.push(RowItem {
                key: n.key.clone(),
                depth,
            });
            if depth < 6 && !panel.collapsed.contains(&n.key) {
                walk(panel, a, a.subtasks(&n.key), depth + 1, out);
            }
        }
    }
    walk(panel, a, a.children(&turn.id, None), 1, &mut out);
    out
}

impl App {
    /// The agent session the panel follows (the active tab's), if any.
    pub fn activity_session(&self) -> Option<String> {
        let id = self.focused_session()?;
        self.session(&id)
            .filter(|s| s.kind.is_agent())
            .map(|s| s.id.clone())
    }

    fn act_rows(&self) -> (Option<String>, Vec<RowItem>) {
        let Some(id) = self.activity_session() else {
            return (None, vec![]);
        };
        let rows = match self.activity.get(&id) {
            Some(a) => rows(&self.act, a),
            None => vec![RowItem {
                key: PARENT.into(),
                depth: 0,
            }],
        };
        (Some(id), rows)
    }

    /// Selected row key, falling back to the first row if it vanished.
    pub fn act_selected(&self) -> Option<String> {
        let (id, rows) = self.act_rows();
        let id = id?;
        let cur = self.act.sel.get(&id);
        cur.filter(|k| rows.iter().any(|r| &r.key == *k))
            .cloned()
            .or_else(|| rows.first().map(|r| r.key.clone()))
    }

    fn act_move(&mut self, d: isize) {
        let (Some(id), rows) = self.act_rows() else {
            return;
        };
        if rows.is_empty() {
            return;
        }
        let cur = self.act_selected();
        let i = cur
            .and_then(|k| rows.iter().position(|r| r.key == k))
            .unwrap_or(0) as isize;
        let n = rows.len() as isize;
        let next = (i + d).clamp(0, n - 1) as usize;
        self.act.sel.insert(id, rows[next].key.clone());
    }

    /// `i`: show / focus / hide, like `g` for source control.
    pub fn activity_toggle(&mut self) {
        if self.activity_session().is_none() && !self.act.all_open {
            return self.toast(
                hive_core::protocol::ToastLevel::Info,
                "activity follows agent tabs — open a Claude or Codex session",
            );
        }
        let docked_space = {
            let main = self.areas.main_full;
            main.width >= self.act.width.clamp(MIN_WIDTH, MAX_WIDTH) + MIN_TERM_COLS
        };
        let showing = self.act.rect.width > 0;
        if self.git.visible {
            // From source control straight to activity.
            self.git.visible = false;
            self.git.focused = false;
            self.act.hidden = false;
            self.act.overlay = !docked_space;
            self.act_focus(false);
        } else if showing && self.act.focused {
            self.act.focused = false;
            if self.act.overlay {
                self.act.overlay = false;
            } else {
                self.act.hidden = true;
            }
        } else if showing {
            self.act_focus(false);
        } else {
            self.act.hidden = false;
            self.act.overlay = !docked_space;
            self.act_focus(false);
        }
        self.ui_dirty = true;
        self.dirty = true;
    }

    pub(crate) fn act_focus(&mut self, from_click: bool) {
        self.act.return_to_term = from_click && self.mode == Mode::Terminal;
        self.act.focused = true;
        self.git.focused = false;
        self.mode = Mode::Nav;
    }

    /// Esc on the list: give focus back where it came from.
    pub(crate) fn act_unfocus(&mut self) {
        self.act.focused = false;
        self.act.overlay = false;
        if std::mem::take(&mut self.act.return_to_term) {
            if let Some(id) = self.focused_session() {
                if self.session(&id).map(|s| s.alive).unwrap_or(false) {
                    self.mode = Mode::Terminal;
                }
            }
        }
    }

    fn act_open_detail(&mut self) {
        let (Some(id), Some(key)) = (self.activity_session(), self.act_selected()) else {
            return;
        };
        self.act.detail.insert(id, key);
        self.act.detail_scroll = 0;
    }

    fn act_close_detail(&mut self) -> bool {
        let Some(id) = self.activity_session() else {
            return false;
        };
        self.act.detail.remove(&id).is_some()
    }

    fn act_step_turn(&mut self, d: isize) {
        let Some(id) = self.activity_session() else {
            return;
        };
        let Some(a) = self.activity.get(&id) else {
            return;
        };
        if a.turns.is_empty() {
            return;
        }
        let cur = viewed_turn(&self.act, a).map(|t| t.id.clone());
        let i = cur
            .and_then(|c| a.turns.iter().position(|t| t.id == c))
            .unwrap_or(a.turns.len() - 1) as isize;
        let next = (i + d).clamp(0, a.turns.len() as isize - 1) as usize;
        if next == a.turns.len() - 1 {
            self.act.turn.remove(&id);
        } else {
            let tid = a.turns[next].id.clone();
            self.act.turn.insert(id.clone(), tid);
        }
        self.act.detail.remove(&id);
    }

    /// The big read-only view of the inspected row.
    fn act_open_large(&mut self) {
        let Some(id) = self.activity_session() else {
            return;
        };
        let Some(a) = self.activity.get(&id) else {
            return;
        };
        let Some(key) = self.act.detail.get(&id).cloned() else {
            return;
        };
        let lines = detail_lines(self, a, &key, 100)
            .into_iter()
            .map(|l| {
                let s: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
                format!("  {s}")
            })
            .collect();
        let title = if key == PARENT {
            "activity · main agent".to_string()
        } else {
            format!(
                "activity · {}",
                a.node(&key).map(|n| n.title()).unwrap_or_default()
            )
        };
        self.overlay = Some(Overlay::Diff {
            title,
            lines,
            scroll: 0,
        });
    }

    /// Keys while the panel has focus. Returns false to let NAV handle it.
    pub fn activity_key(&mut self, key: KeyEvent) -> bool {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        if self.act.scope == Scope::All && self.overview_key(key) {
            self.dirty = true;
            return true;
        }
        let in_detail = self
            .activity_session()
            .map(|id| self.act.detail.contains_key(&id))
            .unwrap_or(false);
        match key.code {
            KeyCode::Char('v') => self.set_scope(Scope::All),
            KeyCode::Char('I') => self.overview_toggle(),
            KeyCode::Char('j') | KeyCode::Down => {
                if in_detail {
                    self.act.detail_scroll = self.act.detail_scroll.saturating_add(1);
                } else {
                    self.act_move(1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if in_detail {
                    self.act.detail_scroll = self.act.detail_scroll.saturating_sub(1);
                } else {
                    self.act_move(-1);
                }
            }
            KeyCode::Home => self.act_move(-10_000),
            KeyCode::End | KeyCode::Char('G') => self.act_move(10_000),
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => {
                if in_detail {
                    self.act_open_large();
                } else {
                    self.act_open_detail();
                }
            }
            KeyCode::Esc | KeyCode::Char('h') | KeyCode::Left => {
                if !self.act_close_detail() {
                    self.act_unfocus();
                }
            }
            KeyCode::Tab => self.act_unfocus(),
            KeyCode::Char(' ') => {
                if let Some(k) = self.act_selected().filter(|k| k != PARENT) {
                    if !self.act.collapsed.remove(&k) {
                        self.act.collapsed.insert(k);
                    }
                }
            }
            KeyCode::Char('[') => self.act_step_turn(-1),
            KeyCode::Char(']') => self.act_step_turn(1),
            KeyCode::Char('o') => {
                // Jump to the owning terminal (where any answer is typed).
                self.act.focused = false;
                self.act.overlay = false;
                if let Some(id) = self.focused_session() {
                    if self.session(&id).map(|s| s.alive).unwrap_or(false) {
                        self.mode = Mode::Terminal;
                    }
                }
            }
            KeyCode::Char('g') => self.git_toggle(),
            KeyCode::Char('i') => self.activity_toggle(),
            KeyCode::Char('<') => {
                self.act.width = (self.act.width + 2).min(MAX_WIDTH);
                self.ui_dirty = true;
            }
            KeyCode::Char('>') => {
                self.act.width = self.act.width.saturating_sub(2).max(MIN_WIDTH);
                self.ui_dirty = true;
            }
            KeyCode::Char('?') => self.overlay = Some(Overlay::help()),
            _ => return false,
        }
        self.dirty = true;
        true
    }

    /// Clicks on the `Activity` / `Git` title tabs of either panel.
    pub fn panel_tab_click(&mut self, kind: MouseEventKind, pos: Position) -> bool {
        if kind != MouseEventKind::Down(MouseButton::Left) {
            return false;
        }
        let Some(tab) = self
            .act
            .tab_hits
            .iter()
            .find(|(r, _)| r.contains(pos))
            .map(|(_, t)| *t)
        else {
            return false;
        };
        match tab {
            PanelTab::Git if !self.git.visible => self.git_toggle(),
            PanelTab::Activity => {
                if self.git.visible {
                    self.act.scope = Scope::Current;
                    self.activity_toggle();
                } else {
                    self.set_scope(Scope::Current);
                }
            }
            PanelTab::All => {
                if self.git.visible || self.act.rect.width == 0 {
                    self.overview_toggle();
                } else {
                    self.set_scope(Scope::All);
                }
            }
            _ => {}
        }
        self.dirty = true;
        true
    }

    /// Click / wheel inside the panel. Returns true if handled.
    pub fn activity_mouse(&mut self, kind: MouseEventKind, col: u16, row: u16) -> bool {
        let pos = Position { x: col, y: row };
        if self.act.rect.width == 0 || !self.act.rect.contains(pos) {
            return false;
        }
        if self.act.scope == Scope::All {
            self.overview_mouse(kind, row);
            self.dirty = true;
            return true;
        }
        let in_detail = self
            .activity_session()
            .map(|id| self.act.detail.contains_key(&id))
            .unwrap_or(false);
        match kind {
            MouseEventKind::ScrollUp => {
                if in_detail {
                    self.act.detail_scroll = self.act.detail_scroll.saturating_sub(1);
                } else {
                    self.act_move(-1);
                }
            }
            MouseEventKind::ScrollDown => {
                if in_detail {
                    self.act.detail_scroll = self.act.detail_scroll.saturating_add(1);
                } else {
                    self.act_move(1);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                // Only a click takes focus.
                if !self.act.focused {
                    self.act_focus(true);
                }
                let hit = self
                    .act
                    .row_hits
                    .iter()
                    .find(|(y, _)| *y == row)
                    .map(|(_, k)| k.clone());
                if let (Some(k), Some(id), false) = (hit, self.activity_session(), in_detail) {
                    if self.act_selected().as_deref() == Some(k.as_str()) {
                        self.act_open_detail();
                    } else {
                        self.act.sel.insert(id, k);
                    }
                }
            }
            _ => {}
        }
        self.dirty = true;
        true
    }

    /// Something in the panel ages with the clock (elapsed / "ago").
    pub fn activity_ticking(&self) -> bool {
        self.act.rect.width > 0
    }
}

// ---------------------------------------------------------------- drawing

pub(crate) fn key_span(k: &str) -> Span<'static> {
    Span::styled(k.to_string(), Style::default().fg(ACCENT).bold())
}

pub(crate) fn dim(t: impl Into<String>) -> Span<'static> {
    Span::styled(t.into(), Style::default().fg(DIM))
}

/// `left ……… right` in `width` columns.
pub(crate) fn spread(
    left: Vec<Span<'static>>,
    right: Span<'static>,
    width: usize,
) -> Line<'static> {
    let rw = right.content.width();
    let room = width.saturating_sub(rw + 1);
    let mut used = 0;
    let mut spans = Vec::new();
    for sp in left {
        let w = sp.content.width();
        if used + w > room {
            let t = fit(&sp.content, room.saturating_sub(used));
            used += t.width();
            spans.push(Span::styled(t, sp.style));
            break;
        }
        used += w;
        spans.push(sp);
    }
    spans.push(Span::raw(" ".repeat(width.saturating_sub(used + rw))));
    spans.push(right);
    Line::from(spans)
}

fn tab_labels(inbox: usize) -> [(String, PanelTab); 3] {
    let all = if inbox > 0 {
        format!(" All {inbox} ")
    } else {
        " All ".into()
    };
    [
        (" Current ".into(), PanelTab::Activity),
        (all, PanelTab::All),
        (" Git ".into(), PanelTab::Git),
    ]
}

/// The panel title: `Current │ All 3 │ Git` with the active one lit; the
/// number is the inbox across every session.
pub fn title_spans(active: PanelTab, focused: bool, inbox: usize) -> Vec<Span<'static>> {
    let on = Style::default()
        .fg(if focused { ACCENT } else { Color::Gray })
        .add_modifier(Modifier::BOLD);
    let off = Style::default().fg(DIM);
    let mut out = vec![];
    for (i, (label, tab)) in tab_labels(inbox).into_iter().enumerate() {
        if i > 0 {
            out.push(Span::styled("│", off));
        }
        let style = if tab == active {
            on
        } else if tab == PanelTab::All && inbox > 0 {
            Style::default().fg(ACCENT)
        } else {
            off
        };
        out.push(Span::styled(label, style));
    }
    out
}

/// Hit rects for `title_spans` drawn on `rect`'s top border.
pub fn title_hits(rect: Rect, inbox: usize) -> Vec<(Rect, PanelTab)> {
    let mut x = rect.x + 1;
    let mut out = vec![];
    for (label, tab) in tab_labels(inbox) {
        let w = label.width() as u16;
        out.push((
            Rect {
                x,
                y: rect.y,
                width: w,
                height: 1,
            },
            tab,
        ));
        x += w + 1;
    }
    out
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let rect = app.act.rect;
    if rect.width == 0 {
        return;
    }
    let focused = app.act.focused && app.mode == Mode::Nav && app.overlay.is_none();
    f.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if focused { ACCENT } else { DIM }))
        .title(Line::from(title_spans(
            match app.act.scope {
                Scope::Current => PanelTab::Activity,
                Scope::All => PanelTab::All,
            },
            focused,
            app.inbox_count(),
        )));
    f.render_widget(block, rect);
    app.act.tab_hits = title_hits(rect, app.inbox_count());
    app.act.row_hits.clear();
    let inner = Rect {
        x: rect.x + 1,
        y: rect.y + 1,
        width: rect.width.saturating_sub(2),
        height: rect.height.saturating_sub(2),
    };
    if inner.height < 3 || inner.width < 10 {
        return;
    }
    let w = inner.width as usize;
    let hints_h = 1u16;
    let body = Rect {
        height: inner.height - hints_h,
        ..inner
    };
    if app.act.scope == Scope::All {
        return crate::overview::draw(f, app, body, inner, focused);
    }
    let Some(id) = app.activity_session() else {
        return;
    };
    let provider = app.session(&id).map(|s| s.kind.label()).unwrap_or_default();
    let a = app
        .activity
        .get(&id)
        .cloned()
        .unwrap_or_else(|| SessionActivity::new(&id, &provider));
    let in_detail = app.act.detail.get(&id).cloned();
    let lines: Vec<(Line<'static>, Option<String>)> = match &in_detail {
        Some(key) => {
            let all = detail_lines(app, &a, key, w);
            let max_scroll = all.len().saturating_sub(body.height as usize) as u16;
            app.act.detail_scroll = app.act.detail_scroll.min(max_scroll);
            all.into_iter()
                .skip(app.act.detail_scroll as usize)
                .map(|l| (l, None))
                .collect()
        }
        None => list_lines(app, &a, w, body.height as usize),
    };
    let sel = app.act_selected();
    for (i, (line, key)) in lines.into_iter().take(body.height as usize).enumerate() {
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
    let hints = if !focused {
        Line::from(vec![
            key_span("i"),
            dim(" focus  "),
            key_span("g"),
            dim(" git"),
        ])
    } else if in_detail.is_some() {
        Line::from(vec![
            key_span("⏎"),
            dim(" larger  "),
            key_span("j/k"),
            dim(" scroll  "),
            key_span("esc"),
            dim(" back"),
        ])
    } else {
        Line::from(vec![
            key_span("⏎"),
            dim(" inspect  "),
            key_span("[ ]"),
            dim(" turns  "),
            key_span("g"),
            dim(" git  "),
            key_span("esc"),
            dim(" back"),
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

/// The list view: parent block, subagents, recent activity. Lines carrying
/// a row key are selectable.
fn list_lines(
    app: &App,
    a: &SessionActivity,
    w: usize,
    height: usize,
) -> Vec<(Line<'static>, Option<String>)> {
    let now = hive_core::now_ms();
    let tick = app.tick;
    let mut out: Vec<(Line<'static>, Option<String>)> = Vec::new();
    let plain = |l: Line<'static>| (l, None::<String>);

    if !app.connected {
        out.push(plain(Line::from(Span::styled(
            fit("⚠ Disconnected · last known state", w),
            Style::default().fg(RED).bold(),
        ))));
    } else if a.restored {
        out.push(plain(Line::from(Span::styled(
            fit("Restored after a daemon restart", w),
            Style::default().fg(ACCENT),
        ))));
    }

    let cur = a.current_turn();
    let turn = viewed_turn(&app.act, a);
    let viewing_old = turn.map(|t| Some(t.id.as_str()) != cur.map(|c| c.id.as_str())) == Some(true);
    let provider = if a.provider.is_empty() {
        "agent".into()
    } else {
        a.provider.clone()
    };
    let title = turn
        .and_then(|t| t.prompt.clone())
        .or_else(|| {
            app.activity_session()
                .and_then(|id| app.session(&id).map(|s| s.title.clone()))
        })
        // A fresh tab is titled after its kind; don't repeat it.
        .filter(|t| !t.is_empty() && *t != provider);
    let mut head = vec![Span::styled(
        provider.clone(),
        Style::default().add_modifier(Modifier::BOLD),
    )];
    if viewing_old {
        let t = turn.unwrap();
        head.push(Span::styled(
            format!(
                " · turn {} of {}",
                t.seq,
                cur.map(|c| c.seq).unwrap_or(t.seq)
            ),
            Style::default().fg(ACCENT),
        ));
    }
    if let Some(t) = title {
        head.push(Span::raw(format!(" · {t}")));
    }
    out.push((spread(head, Span::raw(""), w), Some(PARENT.into())));

    match turn {
        None => {
            out.push(plain(Line::from(vec![
                Span::styled("○", Style::default().fg(DIM)),
                Span::raw(" Waiting for a prompt"),
            ])));
        }
        Some(t) => {
            let (sym, text) = parent_state(a, t, tick);
            let elapsed = match t.started_at {
                Some(s) => dur(t.ended_at.unwrap_or(now) - s),
                None => "—".into(),
            };
            out.push(plain(spread(
                vec![sym, Span::raw(format!(" {text}"))],
                dim(elapsed),
                w,
            )));
            // Attention, always paired with a symbol.
            match &a.attention {
                Some(at) if !viewing_old => {
                    let who = at
                        .owner
                        .as_ref()
                        .and_then(|k| a.node(k))
                        .map(|n| format!("{}: ", n.title()))
                        .unwrap_or_default();
                    out.push(plain(Line::from(Span::styled(
                        fit(&format!("◐ {who}{}", at.label), w),
                        Style::default().fg(MAGENTA).bold(),
                    ))));
                }
                _ if t.outcome == Outcome::Running => {
                    out.push(plain(Line::from(dim("No input needed"))));
                }
                _ => {}
            }
            // What it's doing now, or how it ended.
            let last = a.last_event_at.unwrap_or(now);
            if let Some(tool) = t.tools.last() {
                let mut spans = vec![Span::raw(fit(&tool.label, w.saturating_sub(14)))];
                spans.push(dim(format!(" · {}", ago(now - tool.started_at))));
                out.push(plain(Line::from(spans)));
            } else if let (Some(u), Outcome::Running) = (&t.update, t.outcome) {
                out.push(plain(Line::from(dim(fit(&format!("↳ {u}"), w)))));
            } else if let Some(r) = &t.result {
                out.push(plain(Line::from(dim(fit(&format!("↳ {r}"), w)))));
            }
            if t.outcome == Outcome::Running && now - last >= QUIET_MS {
                out.push(plain(Line::from(Span::styled(
                    format!(
                        "quiet for {} · last event {}",
                        ago(now - last),
                        clock(last, false)
                    ),
                    Style::default().fg(ACCENT),
                ))));
            }
        }
    }

    // Earlier turns that still matter. (Their running subagents are
    // listed below with this turn's.)
    if !viewing_old {
        let failed = a.last_failure.as_ref().filter(|f| {
            cur.and_then(|c| c.started_at)
                .map(|s| f.at < s)
                .unwrap_or(false)
        });
        if failed.is_some() {
            let mut spans = vec![dim("earlier: ")];
            if let Some(f) = failed {
                spans.push(Span::styled(
                    format!("✗ {} ", f.text),
                    Style::default().fg(RED),
                ));
            }
            spans.push(key_span("["));
            out.push(plain(spread(spans, Span::raw(""), w)));
        }
    }

    // Subagents.
    out.push(plain(Line::raw("")));
    if let Some(t) = turn {
        let c = a.counts(&t.id, None);
        let mut right = vec![];
        if c.total() > 0 {
            right.push(format!("{}/{} complete", c.complete, c.total()));
        }
        out.push(plain(spread(
            vec![Span::styled(
                "SUBAGENTS",
                Style::default().fg(Color::Gray).bold(),
            )],
            dim(right.join("")),
            w,
        )));
        let mut extra = vec![];
        if c.running > 0 {
            extra.push(Span::styled(
                format!("{} running ", c.running),
                Style::default().fg(BLUE),
            ));
        }
        if c.failed > 0 {
            extra.push(Span::styled(
                format!("✗ {} failed ", c.failed),
                Style::default().fg(RED),
            ));
        }
        if c.cancelled > 0 {
            extra.push(Span::styled(
                format!("⊘ {} cancelled ", c.cancelled),
                Style::default().fg(ACCENT),
            ));
        }
        if c.unconfirmed > 0 {
            extra.push(dim(format!("? {} unconfirmed", c.unconfirmed)));
        }
        if !extra.is_empty() && c.total() > c.complete {
            out.push(plain(Line::from(extra)));
        }
        if c.total() == 0 {
            let msg = match &a.support {
                Support::Live => dim("No subagents this turn"),
                Support::Pending => dim("No subagents seen yet"),
                Support::Unavailable(_) => {
                    Span::styled("Subagent details unavailable", Style::default().fg(ACCENT))
                }
            };
            out.push(plain(Line::from(msg)));
            if let Support::Unavailable(why) = &a.support {
                for l in wrap(why, w) {
                    out.push(plain(Line::from(dim(l))));
                }
            }
        }
        for row in rows(&app.act, a).into_iter().skip(1) {
            let Some(n) = a.node(&row.key) else { continue };
            let indent = "  ".repeat(row.depth.saturating_sub(1));
            let has_sub = !a.subtasks(&n.key).is_empty();
            let marker = if has_sub {
                if app.act.collapsed.contains(&n.key) {
                    "▸"
                } else {
                    "▾"
                }
            } else {
                " "
            };
            let elapsed = match n.started_at {
                Some(s) => dur(n.ended_at.unwrap_or(now) - s),
                None => "—".into(),
            };
            let mut left = vec![
                Span::raw(format!("{indent}{marker}")),
                outcome_span(n.outcome, tick),
                Span::raw(format!(" {}", n.title())),
            ];
            if n.background {
                left.push(dim(" bg"));
            }
            // Shown on the second line, where a long title can't push it out.
            let tag = if n.resumed > 0 {
                Some("resumed")
            } else if row.depth == 1
                && turn.is_some_and(|t| t.id != n.turn && n.active_turn.as_deref() != Some(&t.id))
            {
                Some("earlier turn")
            } else {
                None
            };
            out.push((spread(left, dim(elapsed), w), Some(n.key.clone())));
            let sub = match n.outcome {
                Outcome::Running => {
                    let what = n
                        .tool
                        .as_ref()
                        .map(|t| t.label.clone())
                        .or_else(|| n.update.clone())
                        .unwrap_or_else(|| "working".into());
                    let age = ago(now - n.last_event_at);
                    let quiet = now - n.last_event_at >= QUIET_MS;
                    let style = if quiet {
                        Style::default().fg(ACCENT)
                    } else {
                        Style::default().fg(DIM)
                    };
                    let tag = tag.map(|t| format!("{t} · ")).unwrap_or_default();
                    Some(Span::styled(
                        fit(
                            &format!("{tag}{what} · {age} ago"),
                            w.saturating_sub(indent.len() + 3),
                        ),
                        style,
                    ))
                }
                Outcome::Failed => Some(Span::styled("failed", Style::default().fg(RED))),
                Outcome::Cancelled => Some(Span::styled("cancelled", Style::default().fg(ACCENT))),
                Outcome::Unconfirmed => Some(dim("unconfirmed · no longer observed")),
                Outcome::Complete => tag.map(dim),
            };
            if let Some(sp) = sub {
                out.push(plain(Line::from(vec![
                    Span::raw(format!("{indent}   ")),
                    sp,
                ])));
            }
        }
    }

    // Recent activity fills what's left (newest at the bottom).
    let room = height.saturating_sub(out.len() + 2);
    if room > 0 && !a.history.is_empty() {
        out.push(plain(Line::raw("")));
        out.push(plain(Line::from(Span::styled(
            "RECENT ACTIVITY",
            Style::default().fg(Color::Gray).bold(),
        ))));
        let start = a.history.len().saturating_sub(room);
        for e in &a.history[start..] {
            let color = match e.kind {
                EntryKind::Failed => RED,
                EntryKind::Attention => MAGENTA,
                EntryKind::Done => GREEN,
                _ => Color::Reset,
            };
            out.push(plain(Line::from(vec![
                dim(format!("{} ", clock(e.at, false))),
                Span::styled(
                    fit(&e.text, w.saturating_sub(6)),
                    Style::default().fg(color),
                ),
            ])));
        }
    }
    out
}

fn field(name: &str, value: impl Into<String>) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{name:<10}"), Style::default().fg(DIM)),
        Span::raw(value.into()),
    ])
}

pub(crate) fn section(name: &str) -> Line<'static> {
    Line::from(Span::styled(
        name.to_string(),
        Style::default().fg(Color::Gray).bold(),
    ))
}

/// Everything known about one row, for the in-panel and large views.
pub fn detail_lines(app: &App, a: &SessionActivity, key: &str, w: usize) -> Vec<Line<'static>> {
    let now = hive_core::now_ms();
    let mut out = Vec::new();
    let body_w = w.saturating_sub(2);
    let push_wrapped = |out: &mut Vec<Line<'static>>, text: &str| {
        for l in wrap(text, body_w) {
            out.push(Line::raw(format!("  {l}")));
        }
    };
    let when = |at: Option<i64>, end: Option<i64>| match at {
        Some(s) => format!(
            "{} · {}{}",
            clock(s, true),
            dur(end.unwrap_or(now) - s),
            if end.is_some() { "" } else { " so far" }
        ),
        None => "not observed".into(),
    };
    if key == PARENT {
        out.push(Line::from(vec![
            dim("‹ "),
            Span::styled("Main agent", Style::default().bold()),
        ]));
        out.push(field("provider", a.provider.clone()));
        let support = match &a.support {
            Support::Live => "hooks reporting".to_string(),
            Support::Pending => "waiting for the first hook event".to_string(),
            Support::Unavailable(r) => format!("subagents unavailable: {r}"),
        };
        out.push(field("events", support));
        let Some(t) = viewed_turn(&app.act, a) else {
            out.push(field("turn", "none yet"));
            return out;
        };
        out.push(field("turn", format!("{} of {}", t.seq, a.turns.len())));
        out.push(field("started", when(t.started_at, t.ended_at)));
        let (_, state) = parent_state(a, t, 0);
        out.push(field("status", state));
        if let Some(at) = a.last_event_at {
            out.push(field(
                "last",
                format!("{} ({} ago)", clock(at, true), ago(now - at)),
            ));
        }
        if let Some(p) = &t.prompt {
            out.push(section("prompt"));
            push_wrapped(&mut out, p);
        }
        if !t.tools.is_empty() {
            out.push(section("running now"));
            for tool in &t.tools {
                out.push(Line::raw(format!(
                    "  {} · {}",
                    tool.label,
                    dur(now - tool.started_at)
                )));
            }
        }
        if let Some(u) = &t.update {
            out.push(section("update"));
            push_wrapped(&mut out, u);
        }
        if !t.recent.is_empty() {
            out.push(section("recent tools"));
            for r in t.recent.iter().rev() {
                out.push(Line::raw(format!("  {r}")));
            }
        }
        if let Some(r) = &t.result {
            out.push(section("result"));
            push_wrapped(&mut out, r);
        }
        if let Some(f) = &a.last_failure {
            out.push(section("last failure"));
            out.push(Line::from(Span::styled(
                format!("  {} {}", clock(f.at, false), f.text),
                Style::default().fg(RED),
            )));
        }
        return out;
    }
    let Some(n) = a.node(key) else {
        out.push(Line::from(dim("no longer tracked")));
        return out;
    };
    out.push(Line::from(vec![
        dim("‹ "),
        outcome_span(n.outcome, app.tick),
        Span::styled(format!(" {}", n.title()), Style::default().bold()),
    ]));
    let mut prov = a.provider.clone();
    if let Some(r) = &n.role {
        prov.push_str(&format!(" · {r}"));
    }
    if let Some(nick) = &n.nickname {
        prov.push_str(&format!(" · {nick}"));
    }
    out.push(field("agent", prov));
    let parent = n
        .parent
        .as_ref()
        .and_then(|p| a.node(p))
        .map(|p| p.title())
        .unwrap_or_else(|| "main agent".into());
    out.push(field("parent", parent));
    out.push(field("status", outcome_word(n.outcome)));
    out.push(field("started", when(n.started_at, n.ended_at)));
    out.push(field(
        "last",
        format!(
            "{} ({} ago)",
            clock(n.last_event_at, true),
            ago(now - n.last_event_at)
        ),
    ));
    if let Some(t) = &n.tool {
        out.push(field(
            "now",
            format!("{} · {}", t.label, dur(now - t.started_at)),
        ));
    }
    if n.background {
        out.push(field("mode", "background"));
    }
    if let Some(r) = n.retry_of.as_ref().and_then(|k| a.node(k)) {
        out.push(field(
            "retry of",
            format!("{} ({})", r.title(), outcome_word(r.outcome)),
        ));
    }
    if n.agent_id.is_none() {
        out.push(field("id", "agent id not reported yet"));
    }
    if let Some(asg) = &n.assignment {
        out.push(section("assignment"));
        push_wrapped(&mut out, asg);
    }
    if let Some(u) = &n.update {
        out.push(section("update"));
        push_wrapped(&mut out, u);
    }
    if !n.recent.is_empty() {
        out.push(section("recent tools"));
        for r in n.recent.iter().rev() {
            out.push(Line::raw(format!("  {r}")));
        }
    }
    let subs = a.subtasks(&n.key);
    if !subs.is_empty() {
        out.push(section("subagents"));
        for s in subs {
            out.push(Line::from(vec![
                Span::raw("  "),
                outcome_span(s.outcome, app.tick),
                Span::raw(format!(" {}", s.title())),
            ]));
        }
    }
    if let Some(r) = &n.result {
        out.push(section("result"));
        push_wrapped(&mut out, r);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use hive_core::config::GlobalConfig;
    use hive_core::protocol::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn session(id: &str, title: &str) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            project: "p".into(),
            worktree: "/w".into(),
            kind: SessionKind::Claude,
            title: title.into(),
            cwd: "/w".into(),
            status: Status::Working,
            alive: true,
            exit_code: None,
            ports: vec![],
            agent_session: None,
            created_at: 1,
            last_prompt: None,
        }
    }

    fn node(key: &str, turn: &str, label: &str, outcome: Outcome) -> TaskNode {
        TaskNode {
            key: key.into(),
            agent_id: Some(key.into()),
            turn: turn.into(),
            label: Some(label.into()),
            started_at: Some(hive_core::now_ms() - 60_000),
            last_event_at: hive_core::now_ms() - 5_000,
            outcome,
            ..Default::default()
        }
    }

    /// Synthetic data: session A has children, B has none.
    fn app() -> App {
        app_rx().0
    }

    fn app_rx() -> (App, tokio::sync::mpsc::UnboundedReceiver<ClientRequest>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(tx, GlobalConfig::default());
        let mut a = SessionActivity::new("A", "claude");
        a.support = Support::Live;
        a.turns.push(Turn {
            id: "t1".into(),
            seq: 1,
            prompt: Some("🚀 ünïcödé prompt with a very long title that never fits".into()),
            started_at: Some(hive_core::now_ms() - 754_000),
            ..Default::default()
        });
        a.nodes
            .push(node("k1", "t1", "API investigation", Outcome::Complete));
        a.nodes.push(node(
            "k2",
            "t1",
            "レビュー 日本語のとても長いラベルです",
            Outcome::Running,
        ));
        let mut grand = node("k3", "t1", "nested", Outcome::Failed);
        grand.parent = Some("k2".into());
        a.nodes.push(grand);
        let mut b = SessionActivity::new("B", "claude");
        b.support = Support::Live;
        b.turns.push(Turn {
            id: "u1".into(),
            seq: 1,
            started_at: Some(1),
            ..Default::default()
        });
        app.on_server(ServerEvent::Snapshot {
            projects: vec![ProjectInfo {
                id: "p".into(),
                name: "p".into(),
                root: "/w".into(),
                worktree_root: "/w-wt".into(),
                base_branch: "main".into(),
                config_source: None,
                config_error: None,
                worktrees: vec![WorktreeInfo {
                    path: "/w".into(),
                    branch: Some("main".into()),
                    head: None,
                    is_main: true,
                    slot: 0,
                    dirty: false,
                    prunable: false,
                }],
                packages: vec![],
                runs: vec![],
                steps: vec![],
                profiles: vec![],
                env_choices: vec![],
                port_stride: 10,
            }],
            sessions: vec![session("A", "a"), session("B", "b")],
            ui_state: None,
            activity: vec![a, b],
        });
        app.sel = 1; // the worktree row
        (app, rx)
    }

    fn render(app: &mut App, w: u16, h: u16) -> Vec<String> {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| crate::ui::draw(f, app)).unwrap();
        let buf = t.backend().buffer().clone();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect())
            .collect()
    }

    #[test]
    fn follows_the_selected_session_without_leaks() {
        let mut app = app();
        assert_eq!(app.activity_session().as_deref(), Some("A"));
        let screen = render(&mut app, 200, 40).join("\n");
        assert!(screen.contains("API investigation"), "{screen}");
        assert!(screen.contains("1/2 complete"));
        // Tab 2 is B: none of A's children, and the honest empty state.
        app.on_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
        assert_eq!(app.activity_session().as_deref(), Some("B"));
        let screen = render(&mut app, 200, 40).join("\n");
        assert!(!screen.contains("API investigation"));
        assert!(screen.contains("No subagents this turn"));
    }

    #[test]
    fn events_never_move_focus_or_selection() {
        let mut app = app();
        render(&mut app, 200, 40);
        app.on_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        assert!(app.act.focused);
        app.on_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        app.on_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(app.act_selected().as_deref(), Some("k2"));
        // Enter TERM in another way, then a burst of updates arrives.
        app.mode = Mode::Terminal;
        let mut a = app.activity["A"].clone();
        for i in 0..50 {
            a.nodes
                .insert(0, node(&format!("new{i}"), "t1", "burst", Outcome::Running));
            let mut slim = a.clone();
            slim.history.clear();
            app.on_server(ServerEvent::ActivityUpsert {
                activity: slim,
                appended: vec![ActivityEntry {
                    at: i,
                    kind: EntryKind::Info,
                    text: format!("e{i}"),
                    node: None,
                }],
            });
        }
        assert_eq!(app.mode, Mode::Terminal);
        assert!(app.overlay.is_none());
        // Selection is by identity, so inserted rows don't shift it.
        assert_eq!(app.act_selected().as_deref(), Some("k2"));
        assert_eq!(app.activity["A"].history.len(), 50);
    }

    #[test]
    fn overview_inbox_opens_the_exact_session() {
        let (mut app, mut rx) = app_rx();
        // A: a subagent asks for approval. B: finished, unread.
        let mut a = app.activity["A"].clone();
        a.attention = Some(Attention {
            kind: AttentionKind::Permission,
            label: "Approve: Running npm test".into(),
            owner: Some("k2".into()),
            at: hive_core::now_ms() - 2_000,
        });
        let mut b = app.activity["B"].clone();
        b.turns[0].outcome = Outcome::Complete;
        b.turns[0].ended_at = Some(hive_core::now_ms() - 1_000);
        b.turns[0].result = Some("Shipped it".into());
        let mut sa = session("A", "alpha");
        sa.status = Status::Waiting;
        let mut sb = session("B", "beta");
        sb.status = Status::Done;
        for s in [sa, sb] {
            app.on_server(ServerEvent::SessionUpsert(s));
        }
        for x in [a, b] {
            app.on_server(ServerEvent::ActivityUpsert {
                activity: x,
                appended: vec![],
            });
        }
        let key = |app: &mut App, c: KeyCode| app.on_key(KeyEvent::new(c, KeyModifiers::NONE));
        render(&mut app, 200, 40);
        key(&mut app, KeyCode::Char('I'));
        let screen = render(&mut app, 200, 40).join("\n");
        assert_eq!(app.act.scope, Scope::All);
        assert!(screen.contains("All 3"), "{screen}"); // A waits + k3 failed, B done
        assert!(screen.contains("INBOX") && screen.contains("AGENTS"));
        assert!(screen.contains("Approve: Running npm test"));
        assert!(screen.contains("Finished: Shipped it"));

        // Bursts of events never move the selection.
        key(&mut app, KeyCode::Char('j'));
        let picked = app.act.all_sel.clone();
        app.on_server(ServerEvent::ActivityUpsert {
            activity: app.activity["A"].clone(),
            appended: vec![],
        });
        assert_eq!(app.act.all_sel, picked);

        // x on B's completion marks it seen; nothing else is sent.
        let items = app.inbox_all();
        assert_eq!(items[0].kind, InboxKind::NeedsYou);
        let done = app
            .overview_targets()
            .into_iter()
            .position(
                |t| matches!(&t, crate::overview::Target::Inbox(i) if i.kind == InboxKind::Done),
            )
            .unwrap();
        while app.overview_selected().map(|t| t.key()) != Some(app.overview_targets()[done].key()) {
            key(&mut app, KeyCode::Char('j'));
        }
        while rx.try_recv().is_ok() {}
        key(&mut app, KeyCode::Char('x'));
        assert!(matches!(rx.try_recv(), Ok(ClientRequest::MarkSeen { session }) if session == "B"));

        // Enter on the decision: A, on the subagent that asked, panel kept.
        key(&mut app, KeyCode::Home);
        key(&mut app, KeyCode::Enter);
        render(&mut app, 200, 40);
        assert_eq!(app.focused_session().as_deref(), Some("A"));
        assert_eq!(app.act.scope, Scope::Current);
        assert_eq!(app.act_selected().as_deref(), Some("k2"));
        assert!(app.act.focused && app.mode == Mode::Nav);
        while let Ok(r) = rx.try_recv() {
            assert!(
                !matches!(r, ClientRequest::Input { .. }),
                "no keys to a terminal"
            );
        }
        // x on a decision only explains; it can't be dismissed.
        key(&mut app, KeyCode::Char('v'));
        key(&mut app, KeyCode::Home);
        key(&mut app, KeyCode::Char('x'));
        assert!(rx.try_recv().is_err());
        for (w, h) in [(200, 40), (120, 30), (100, 24), (80, 20), (60, 12), (40, 8)] {
            render(&mut app, w, h);
        }
    }

    #[test]
    fn running_children_survive_a_new_prompt() {
        let mut app = app();
        // You send another message: t2 starts while k2 (from t1) runs on.
        let mut a = app.activity["A"].clone();
        a.turns.push(Turn {
            id: "t2".into(),
            seq: 2,
            prompt: Some("next thing".into()),
            started_at: Some(hive_core::now_ms() - 1_000),
            ..Default::default()
        });
        app.on_server(ServerEvent::ActivityUpsert {
            activity: a,
            appended: vec![],
        });
        let keys: Vec<String> = rows(&app.act, &app.activity["A"])
            .into_iter()
            .map(|r| r.key)
            .collect();
        assert_eq!(
            keys,
            vec![PARENT, "k2", "k3"],
            "running k2 (and its child) stay; done k1 doesn't"
        );
        let screen = render(&mut app, 200, 40).join("\n");
        assert!(screen.contains("earlier"), "{screen}");
        assert!(!screen.contains("No subagents this turn"));
        assert!(!screen.contains("API investigation"));
    }

    #[test]
    fn overview_narrow_opens_and_closes() {
        let mut app = app();
        render(&mut app, 100, 30);
        assert_eq!(app.act.rect.width, 0, "no room to dock");
        let key = |app: &mut App, c: KeyCode| app.on_key(KeyEvent::new(c, KeyModifiers::NONE));
        key(&mut app, KeyCode::Char('I'));
        render(&mut app, 100, 30);
        assert!(app.act.rect.width > 0 && app.act.focused && app.act.overlay);
        key(&mut app, KeyCode::Esc);
        render(&mut app, 100, 30);
        assert_eq!(
            app.act.rect.width, 0,
            "esc closes the overlay: {:?}",
            app.act
        );
    }

    #[test]
    fn inspect_git_and_back() {
        let mut app = app();
        render(&mut app, 200, 40);
        let key = |app: &mut App, c: KeyCode| app.on_key(KeyEvent::new(c, KeyModifiers::NONE));
        key(&mut app, KeyCode::Char('i'));
        key(&mut app, KeyCode::Char('j'));
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.act.detail_of("A").map(String::as_str), Some("k1"));
        let screen = render(&mut app, 200, 40).join("\n");
        assert!(screen.contains("main agent") && screen.contains("complete"));
        key(&mut app, KeyCode::Enter);
        assert!(matches!(app.overlay, Some(Overlay::Diff { .. })));
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Esc);
        assert!(app.act.detail_of("A").is_none() && app.act.focused);
        // Git takes the slot; closing it brings activity back.
        key(&mut app, KeyCode::Char('g'));
        render(&mut app, 200, 40);
        assert!(app.git.visible && app.act.rect.width == 0);
        key(&mut app, KeyCode::Char('g'));
        render(&mut app, 200, 40);
        assert!(!app.git.visible && app.act.rect.width > 0);
        // Hidden on request, and it stays hidden.
        key(&mut app, KeyCode::Char('i'));
        key(&mut app, KeyCode::Char('i'));
        render(&mut app, 200, 40);
        assert!(app.act.hidden && app.act.rect.width == 0);
    }

    #[test]
    fn renders_safely_everywhere() {
        for (w, h) in [(200, 40), (120, 30), (80, 12), (60, 8), (40, 5), (20, 3)] {
            let mut app = app();
            render(&mut app, w, h);
            app.on_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
            let lines = render(&mut app, w, h);
            assert_eq!(lines.len(), h as usize);
            if w <= 120 {
                // Narrow: an overlay; the terminal pane keeps its width.
                assert!(app.areas.pane.width + 2 >= app.areas.main_full.width.min(w));
            }
            app.connected = false;
            render(&mut app, w, h);
            app.act.focused = true;
            app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            render(&mut app, w, h);
        }
    }

    #[test]
    fn fit_and_wrap_use_display_width() {
        assert_eq!(fit("hello", 10), "hello");
        assert_eq!(fit("hello world", 6), "hello…");
        assert_eq!(fit("日本語テキスト", 7), "日本語…");
        assert!(fit("日本語テキスト", 7).width() <= 7);
        assert_eq!(wrap("aaaa bbbb cc", 9), vec!["aaaa bbbb", "cc"]);
        assert!(wrap(&"x".repeat(50), 10).iter().all(|l| l.width() <= 10));
    }

    #[test]
    fn durations() {
        assert_eq!(dur(45_000), "45s");
        assert_eq!(dur(754_000), "12m34s");
        assert_eq!(dur(3_725_000), "1h02m");
        assert_eq!(ago(240_000), "4m");
        assert_eq!(dur(-5), "0s");
    }

    #[test]
    fn placement() {
        let p = ActivityPanel::new(44);
        let wide = Rect::new(34, 0, 166, 40);
        let (r, docked) = p.place(wide, true);
        assert!(docked);
        assert_eq!(r.unwrap().width, 44);
        // Narrow: never docks (the terminal keeps its width) until opened.
        let narrow = Rect::new(34, 0, 86, 30);
        assert_eq!(p.place(narrow, true), (None, false));
        let p = ActivityPanel {
            overlay: true,
            ..ActivityPanel::new(44)
        };
        let (r, docked) = p.place(narrow, true);
        assert!(!docked && r.is_some());
        assert_eq!(p.place(wide, false), (None, false));
    }
}
