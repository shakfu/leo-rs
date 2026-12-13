//! Language servers: keeping them in step with the outline, and acting on
//! what they send back. `leolsp` does the protocol and the position mapping.
//!
//! The servers see committed text only. While INSERT types into the working
//! copy nothing is sent, as neovim's default `update_in_insert = false`; the
//! change goes out once Escape commits it.

use std::time::{Duration, Instant};

use leolsp::{BodyEdit, CodeAction, Event, Request, Severity, Target};

use super::*;

/// How long the outline must be still before the servers are sent it.
const DEBOUNCE: Duration = Duration::from_millis(150);

/// The language servers' state, as the status bar's dot shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Servers {
    /// None has started yet.
    Idle,
    Running,
    /// One would not start, or stopped.
    Failed,
}

impl App {
    /// The body's errors and warnings, counted.
    pub fn diagnostic_counts(&self) -> (usize, usize) {
        let count = |s: Severity| self.diagnostics.iter().filter(|d| d.severity == s).count();
        (count(Severity::Error), count(Severity::Warning))
    }

    /// The servers' state, a failure first; None while none is configured.
    pub fn servers(&self) -> Option<Servers> {
        let states: Vec<leolsp::ServerState> = self
            .lsp
            .as_ref()?
            .status()
            .into_iter()
            .map(|(_, s)| s)
            .collect();
        Some(
            if states
                .iter()
                .any(|s| matches!(s, leolsp::ServerState::Failed(_)))
            {
                Servers::Failed
            } else if states.contains(&leolsp::ServerState::Running) {
                Servers::Running
            } else {
                Servers::Idle
            },
        )
    }

    /// Sync the servers and act on what they sent. True if anything changed
    /// that a front end draws. Call it often: every frame, or every tick.
    pub fn poll(&mut self) -> bool {
        // A whole colouring made on a thread, ready to draw.
        let recolour = self.colouring.poll();
        let mut called = self.poll_mcp();
        called |= self.poll_shell();
        for plugin in crate::plugins::all() {
            called |= plugin.poll(self);
        }
        let Some(lsp) = self.lsp.as_mut() else {
            return recolour || called;
        };
        let now = (self.doc.outline().generation, self.current.v);
        let moved = self.lsp_synced.map(|s| s.1) != Some(now.1);
        let edited = self.lsp_synced.map(|s| s.0) != Some(now.0);
        let mut events = Vec::new();
        let due = edited
            && self
                .lsp_dirty_since
                .get_or_insert_with(Instant::now)
                .elapsed()
                >= DEBOUNCE;
        if moved || due {
            events = lsp.sync(self.doc.outline(), &self.current);
            self.lsp_synced = Some(now);
            self.lsp_dirty_since = None;
        }
        events.extend(lsp.poll(self.doc.outline()));
        let changed = moved || !events.is_empty();
        for event in events {
            self.lsp_event(event);
        }
        if changed {
            self.refresh_diagnostics();
        }
        changed || recolour || called
    }

    /// Start the language servers the settings name, or none if they turn
    /// them off; servers already running stop. Their workspace is the
    /// outline's directory. `wake` is called when a server sends a message.
    pub fn set_lsp(&mut self, settings: &crate::config::Config, wake: leolsp::server::Wake) {
        self.lsp = None;
        self.diagnostics.clear();
        self.lsp_synced = None;
        if !settings.lsp || settings.servers.is_empty() {
            return;
        }
        let file = &self.outline().file_name;
        let root = match file.is_empty() {
            true => std::env::current_dir().ok(),
            false => std::path::absolute(file)
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_path_buf())),
        };
        let root = root.unwrap_or_else(|| ".".into());
        self.lsp = Some(leolsp::Lsp::new(settings.servers.clone(), root, wake));
    }

    /// When `poll` next has work it cannot do yet: the end of a debounce,
    /// or of the pause before a partial colouring is made whole, or a look at
    /// the thread making it or at a run of entangled.
    pub fn poll_after(&self) -> Option<Duration> {
        let sync = self
            .lsp_dirty_since
            .map(|since| DEBOUNCE.saturating_sub(since.elapsed()));
        let plugins = crate::plugins::all()
            .iter()
            .filter_map(|p| p.poll_after(self));
        [sync, self.colouring.due_in(), self.shell_poll_after()]
            .into_iter()
            .flatten()
            .chain(plugins)
            .min()
    }

    fn refresh_diagnostics(&mut self) {
        self.diagnostics = match &self.lsp {
            Some(lsp) => lsp.diagnostics(self.current.gnx(self.doc.outline())),
            None => Vec::new(),
        };
    }

    /// Send the outline now, so a request is answered about this text.
    fn sync_now(&mut self) {
        let Some(lsp) = self.lsp.as_mut() else { return };
        let events = lsp.sync(self.doc.outline(), &self.current);
        self.lsp_synced = Some((self.doc.outline().generation, self.current.v));
        self.lsp_dirty_since = None;
        for event in events {
            self.lsp_event(event);
        }
    }

    /// Ask about the body cursor. The answer arrives through `poll`.
    pub fn lsp_request(&mut self, request: Request) {
        if self.lsp.is_none() {
            self.message =
                "no language server: name one in the settings, as lsp-python = \"pylsp\"".into();
            return;
        }
        self.sync_now();
        let gnx = self.current.gnx(self.doc.outline()).to_string();
        let (row, col) = self.editor.cursor;
        let lsp = self.lsp.as_mut().expect("checked");
        if let Err(e) = lsp.request(&gnx, row, col, request) {
            self.message = e;
        }
    }

    pub(super) fn lsp_event(&mut self, event: Event) {
        // An answer that arrives while a line or a change is being typed
        // would move the cursor or the text under the typing.
        let idle = self.mode == Mode::Normal && self.buffer.is_none();
        match event {
            Event::Diagnostics | Event::Tokens => {}
            Event::Message(m) => self.message = m,
            Event::Hover(lines) if lines.is_empty() => self.message = "no hover information".into(),
            Event::Hover(lines) if idle => {
                self.help_scroll = 0;
                self.overlay = Some(("hover".to_string(), lines));
                self.mode = Mode::Help;
            }
            Event::Definition(targets) if idle => match targets.into_iter().next() {
                None => self.message = "no definition found".into(),
                Some(Target::Body(at)) => self.go_to_body(&at.gnx, at.row, at.col),
                Some(Target::File { path, line, .. }) => {
                    self.message = format!(
                        "definition at {}:{}, in a file this outline does not hold",
                        path.display(),
                        line + 1
                    )
                }
            },
            Event::Rename(Err(e)) => self.message = format!("rename refused: {e}"),
            Event::Rename(Ok(edits)) if idle => {
                self.apply_edits(edits, "rename", "renamed");
            }
            // Completions come while typing: that is when they are asked for.
            Event::Completions(items) => self.offer_completions(items),
            // So do signatures; asked for in NORMAL, one is a message.
            Event::References(targets) if idle => self.gather_references(targets),
            Event::Signature(sig) if self.mode == Mode::Insert => self.signature = sig,
            Event::Signature(None) => self.message = "not in a call".into(),
            Event::Signature(Some(sig)) => self.message = signature_line(&sig),
            Event::CodeActions(list) if list.is_empty() => {
                self.message = "no code actions here".into()
            }
            Event::CodeActions(list) if idle => self.offer_code_actions(list),
            Event::Edit(label, Err(e)) => self.message = format!("{label} refused: {e}"),
            Event::Edit(label, Ok(edits)) if idle => {
                self.apply_edits(edits, &label, &format!("applied {label}"));
            }
            Event::Hover(_)
            | Event::References(_)
            | Event::Definition(_)
            | Event::Rename(_)
            | Event::CodeActions(_)
            | Event::Edit(..) => {
                self.message = "a language server answered while you were typing; ask again".into()
            }
        }
    }

    /// The nodes holding references, cloned under a new last top-level node
    /// as `clone-find-all` gathers matches: `Found N:references to NAME`.
    pub fn gather_references(&mut self, targets: Vec<Target>) {
        let lines = self.body_buffer();
        let (row, col) = self.editor.cursor;
        let name = word_at(lines.get(row).map_or("", |l| l.as_str()), col);
        let mut gnxs: Vec<String> = Vec::new();
        let mut elsewhere = 0;
        for t in targets {
            match t {
                Target::Body(at) if !gnxs.contains(&at.gnx) => gnxs.push(at.gnx),
                Target::Body(_) => {}
                Target::File { .. } => elsewhere += 1,
            }
        }
        let outside = match elsewhere {
            0 => String::new(),
            n => format!("; {n} in files this outline does not hold"),
        };
        let pattern = format!("references to {name}");
        let found = self
            .doc
            .clone_find_all(&pattern, "lsp-references", true, |o, p| {
                gnxs.iter().any(|g| g == p.gnx(o))
            });
        match found {
            Some((found, n)) => {
                self.focus = Focus::Tree;
                self.select(found);
                self.message = format!("found {n} nodes with {pattern}{outside}");
            }
            None => self.message = format!("no {pattern} in this outline{outside}"),
        }
    }

    /// Select node `gnx`, this position of it if it is current, and put the
    /// body cursor at row, col.
    pub fn go_to_body(&mut self, gnx: &str, row: usize, col: usize) {
        let o = self.doc.outline();
        let target = match self.current.gnx(o) == gnx {
            true => Some(self.current.clone()),
            false => o.position_of_gnx(gnx),
        };
        let Some(p) = target else {
            self.message = "the definition's node is gone".into();
            return;
        };
        self.select(p);
        self.focus = Focus::Body;
        self.editor.cursor = (row, col);
        self.editor.desired_col = col;
        let lines = self.body_buffer();
        self.editor.clamp(&lines);
        self.scroll_to_cursor();
    }

    /// Show the code actions in the overlay, numbered, for a digit or
    /// `:lsp-code-action N` to apply.
    fn offer_code_actions(&mut self, list: Vec<CodeAction>) {
        self.code_action_selected = list.iter().position(|a| a.preferred).unwrap_or(0);
        self.code_actions = list;
        self.code_actions_at = self.doc.outline().generation;
        self.help_scroll = 0;
        self.overlay = Some((CODE_ACTIONS.to_string(), self.code_action_lines()));
        self.mode = Mode::Help;
    }

    /// The overlay's lines: each action numbered, `>` at the selected one,
    /// `*` at a preferred one.
    fn code_action_lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .code_actions
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let at = if i == self.code_action_selected {
                    ">"
                } else {
                    " "
                };
                let preferred = if a.preferred { "*" } else { " " };
                let kind = a
                    .kind
                    .as_deref()
                    .map_or(String::new(), |k| format!("  ({k})"));
                format!("{at}{:>2}{preferred} {}{kind}", i + 1, a.title)
            })
            .collect();
        lines.push(String::new());
        lines.push("Up/Down or j/k selects, Enter or 1-9 applies; q closes".into());
        lines
    }

    /// While the code actions are shown: the arrows and j/k move the
    /// selection, Enter applies it, a digit applies that one.
    pub(super) fn code_action_key(&mut self, event: &KeyEvent) -> bool {
        let offered = self
            .overlay
            .as_ref()
            .is_some_and(|(name, _)| name == CODE_ACTIONS);
        if !offered || !event.modifiers.is_empty() {
            return false;
        }
        let last = self.code_actions.len().saturating_sub(1);
        let chosen = match event.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.code_action_selected = self.code_action_selected.saturating_sub(1);
                None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.code_action_selected = (self.code_action_selected + 1).min(last);
                None
            }
            KeyCode::Enter => Some(self.code_action_selected),
            KeyCode::Char(c) => match c.to_digit(10) {
                Some(n) if n > 0 => Some(n as usize - 1),
                _ => return false,
            },
            _ => return false,
        };
        match chosen {
            Some(i) => {
                self.run("close-help", 1);
                self.apply_code_action(i);
            }
            None => {
                let lines = self.code_action_lines();
                self.overlay = Some((CODE_ACTIONS.to_string(), lines));
            }
        }
        true
    }

    /// Apply code action `i` of those last offered: its edit, then its
    /// command, which the server runs and may answer with an edit.
    pub fn apply_code_action(&mut self, i: usize) {
        let Some(action) = self.code_actions.get(i).cloned() else {
            self.message = format!("no code action {}", i + 1);
            return;
        };
        if self.code_actions_at != self.doc.outline().generation {
            self.message = "the text changed since the code actions were offered; ask again".into();
            return;
        }
        self.code_actions.clear();
        match action.edit {
            Some(Err(e)) => {
                self.message = format!("code action refused: {e}");
                return;
            }
            Some(Ok(edits)) => {
                let done = format!("applied {}", action.title);
                if !self.apply_edits(edits, "code action", &done) {
                    return;
                }
            }
            None => self.message = format!("running {}", action.title),
        }
        let Some(command) = &action.command else {
            return;
        };
        self.sync_now();
        let gnx = self.current.gnx(self.doc.outline()).to_string();
        if let Some(lsp) = self.lsp.as_mut() {
            if let Err(e) = lsp.execute(&gnx, command) {
                self.message = e;
            }
        }
    }

    /// Apply a server's edits as one undo step, every body or none. `what`
    /// names them in a refusal, `done` in the message after. False if
    /// refused.
    fn apply_edits(&mut self, edits: Vec<BodyEdit>, what: &str, done: &str) -> bool {
        let o = self.doc.outline();
        let mut bodies: Vec<(Position, String, Vec<BodyEdit>)> = Vec::new();
        for edit in edits {
            match bodies
                .iter_mut()
                .find(|(p, _, _)| p.gnx(o) == edit.start.gnx)
            {
                Some((_, _, list)) => list.push(edit),
                None => {
                    let found = o.position_of_gnx(&edit.start.gnx);
                    let Some(p) = found else {
                        self.message = format!("{what} refused: a node it edits is gone");
                        return false;
                    };
                    let text = p.b(o).to_string();
                    bodies.push((p, text, vec![edit]));
                }
            }
        }
        let mut changed = Vec::new();
        for (p, text, mut list) in bodies {
            // Last first, so each edit's offsets are still those of `text`.
            list.sort_by_key(|e| std::cmp::Reverse((e.start.row, e.start.col)));
            let mut text = text;
            for e in list {
                let (Some(a), Some(b)) = (
                    offset(&text, e.start.row, e.start.col),
                    offset(&text, e.end.row, e.end.col),
                ) else {
                    self.message = format!("{what} refused: an edit is outside its body");
                    return false;
                };
                if a > b {
                    self.message = format!("{what} refused: an edit ends before it starts");
                    return false;
                }
                text.replace_range(a..b, &e.text);
            }
            changed.push((p, text));
        }
        let n = changed.len();
        self.doc.begin_group(what);
        for (p, text) in changed {
            self.doc.set_body(&p, &text);
        }
        self.doc.end_group();
        let lines = self.body_buffer();
        self.editor.clamp(&lines);
        self.message = format!("{done} in {}", plural(n, "node"));
        true
    }

    /// `]d` and `[d`: the next or previous diagnostic in this body, round
    /// past the end, as neovim's.
    pub fn next_diagnostic(&mut self, forward: bool, count: usize) {
        if self.diagnostics.is_empty() {
            self.message = "no diagnostics".into();
            return;
        }
        let mut at = self.editor.cursor;
        for _ in 0..count.max(1) {
            let starts = self.diagnostics.iter().map(|d| (d.row, d.col));
            at = match forward {
                true => starts
                    .clone()
                    .find(|s| *s > at)
                    .or_else(|| starts.clone().next()),
                false => starts
                    .clone()
                    .rev()
                    .find(|s| *s < at)
                    .or_else(|| starts.clone().next_back()),
            }
            .expect("not empty");
        }
        self.focus = Focus::Body;
        self.editor.cursor = at;
        self.editor.desired_col = at.1;
        self.scroll_to_cursor();
        if let Some(d) = self.diagnostic_at(at.0) {
            self.message = diagnostic_line(d);
        }
    }

    /// The first diagnostic on body row `row`.
    pub fn diagnostic_at(&self, row: usize) -> Option<&leolsp::BodyDiagnostic> {
        self.diagnostics
            .iter()
            .find(|d| d.row <= row && row <= d.end_row)
    }

    /// Each configured server and its state, one line each.
    pub fn lsp_status_lines(&self) -> Vec<String> {
        let Some(lsp) = &self.lsp else {
            return vec![
                "no language server: name one in the settings, as lsp-python = \"pylsp\"".into(),
            ];
        };
        lsp.status()
            .into_iter()
            .map(|(cfg, state)| {
                let state = match state {
                    leolsp::ServerState::NotStarted => {
                        "not started: no node in its language visited".to_string()
                    }
                    leolsp::ServerState::Starting => "starting".to_string(),
                    leolsp::ServerState::Running => "running".to_string(),
                    leolsp::ServerState::Failed(why) => format!("failed: {why}"),
                };
                format!("{}: {}  ({state})", cfg.language, cfg.command)
            })
            .collect()
    }

    /// `:lsp-status`: the servers' states and their log, in the overlay.
    pub fn show_lsp_status(&mut self) {
        let mut lines = self.lsp_status_lines();
        if let Some(lsp) = &self.lsp {
            lines.push(String::new());
            let log: Vec<&String> = lsp.log().collect();
            match log.is_empty() {
                true => lines.push("nothing logged".into()),
                false => lines.extend(log.into_iter().cloned()),
            }
        }
        self.help_scroll = 0;
        self.overlay = Some(("language servers".to_string(), lines));
        self.mode = Mode::Help;
    }

    /// `:lsp-restart`: stop the servers; each starts again, a failed one too,
    /// when a node in its language is next visited.
    pub fn restart_lsp(&mut self) {
        let Some(lsp) = self.lsp.as_mut() else {
            self.message =
                "no language server: name one in the settings, as lsp-python = \"pylsp\"".into();
            return;
        };
        lsp.restart();
        self.diagnostics.clear();
        self.lsp_synced = None;
        self.message = "language servers restarted".into();
    }

    /// `:lsp-diagnostics`: this body's diagnostics, in the help overlay.
    pub fn show_diagnostics(&mut self) {
        let lines = match self.diagnostics.is_empty() {
            true => vec!["no diagnostics".to_string()],
            false => self
                .diagnostics
                .iter()
                .map(|d| format!("{}:{}  {}", d.row + 1, d.col + 1, diagnostic_line(d)))
                .collect(),
        };
        self.help_scroll = 0;
        self.overlay = Some(("diagnostics".to_string(), lines));
        self.mode = Mode::Help;
    }
}

/// The overlay's title while code actions are offered.
pub const CODE_ACTIONS: &str = "code actions";

/// `E: message`, with the severity's letter, as the status line shows it.
/// The identifier at or before character `col` of `line`.
fn word_at(line: &str, col: usize) -> String {
    let chars: Vec<char> = line.chars().collect();
    let word = |c: &char| c.is_alphanumeric() || *c == '_';
    let mut start = col.min(chars.len());
    while start > 0 && word(&chars[start - 1]) {
        start -= 1;
    }
    let end = (col..chars.len())
        .find(|&i| !word(&chars[i]))
        .unwrap_or(chars.len());
    chars[start..end.max(start)].iter().collect()
}

/// A signature as one line, its active parameter in brackets: `f(a, [b])`.
pub fn signature_line(sig: &leolsp::Signature) -> String {
    match &sig.active {
        Some(r) => format!(
            "{}[{}]{}",
            &sig.label[..r.start],
            &sig.label[r.clone()],
            &sig.label[r.end..]
        ),
        None => sig.label.clone(),
    }
}

pub fn diagnostic_line(d: &leolsp::BodyDiagnostic) -> String {
    let letter = match d.severity {
        Severity::Error => 'E',
        Severity::Warning => 'W',
        Severity::Information => 'I',
        Severity::Hint => 'H',
    };
    let first = d.message.lines().next().unwrap_or("");
    format!("{letter}: {first}")
}

/// The byte offset of row, character column col in `text`; a column past the
/// end of its line is the line's end.
fn offset(text: &str, row: usize, col: usize) -> Option<usize> {
    let mut start = 0;
    for (i, line) in text.split_inclusive('\n').enumerate() {
        if i == row {
            let body = line.trim_end_matches('\n');
            let at = body.char_indices().nth(col).map_or(body.len(), |(b, _)| b);
            return Some(start + at);
        }
        start += line.len();
    }
    // The row after a final newline is the end of the text.
    (row == text.split_inclusive('\n').count() && col == 0).then_some(text.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use leolsp::{BodyDiagnostic, BodyPos};

    fn app(body: &str) -> App {
        let mut doc = Document::new_empty("");
        let root = doc.outline().root_position().unwrap();
        doc.set_body(&root, body);
        doc.clear_undo();
        App::new(doc)
    }

    fn pos(app: &App, row: usize, col: usize) -> BodyPos {
        BodyPos {
            gnx: app.current.gnx(app.outline()).to_string(),
            row,
            col,
        }
    }

    fn diag(row: usize, col: usize) -> BodyDiagnostic {
        BodyDiagnostic {
            row,
            col,
            end_row: row,
            end_col: col + 1,
            severity: Severity::Warning,
            message: format!("at {row}"),
        }
    }

    #[test]
    fn an_offset_counts_characters_and_stops_at_the_line_end() {
        let text = "ab\nc\u{e9}d\n";
        assert_eq!(offset(text, 0, 1), Some(1));
        assert_eq!(offset(text, 1, 2), Some(6));
        assert_eq!(offset(text, 1, 99), Some(7));
        assert_eq!(offset(text, 2, 0), Some(8));
        assert_eq!(offset(text, 3, 0), None);
    }

    #[test]
    fn edits_apply_as_one_undo_step() {
        let mut app = app("def f():\n    return f\n");
        let edits = vec![
            BodyEdit {
                start: pos(&app, 0, 4),
                end: pos(&app, 0, 5),
                text: "go".into(),
            },
            BodyEdit {
                start: pos(&app, 1, 11),
                end: pos(&app, 1, 12),
                text: "go".into(),
            },
        ];
        app.lsp_event(Event::Rename(Ok(edits)));
        assert_eq!(app.current.b(app.outline()), "def go():\n    return go\n");
        assert_eq!(app.message, "renamed in 1 node");
        app.doc.undo();
        assert_eq!(app.current.b(app.outline()), "def f():\n    return f\n");
    }

    fn fix(app: &App, title: &str, row: usize, text: &str) -> CodeAction {
        CodeAction {
            title: title.into(),
            kind: Some("quickfix".into()),
            preferred: false,
            edit: Some(Ok(vec![BodyEdit {
                start: pos(app, row, 0),
                end: pos(app, row, 1),
                text: text.into(),
            }])),
            command: None,
        }
    }

    #[test]
    fn a_digit_applies_an_offered_code_action() {
        let mut app = app("a\nb\n");
        let list = vec![fix(&app, "first", 0, "A"), fix(&app, "second", 1, "B")];
        app.lsp_event(Event::CodeActions(list));
        assert_eq!(app.mode, Mode::Help);
        let (name, lines) = app.overlay.clone().unwrap();
        assert_eq!(name, CODE_ACTIONS);
        assert_eq!(lines[0], "> 1  first  (quickfix)");
        assert_eq!(lines[1], "  2  second  (quickfix)");
        app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.current.b(app.outline()), "a\nB\n");
        assert_eq!(app.message, "applied second in 1 node");
        // The list is spent.
        app.run_command_line("lsp-code-action 1");
        assert_eq!(app.message, "no code action 1");
    }

    #[test]
    fn the_arrows_select_a_code_action_and_enter_applies_it() {
        let mut app = app("a\nb\nc\n");
        let mut preferred = fix(&app, "second", 1, "B");
        preferred.preferred = true;
        let list = vec![
            fix(&app, "first", 0, "A"),
            preferred,
            fix(&app, "third", 2, "C"),
        ];
        app.lsp_event(Event::CodeActions(list));
        // The preferred one starts selected.
        assert_eq!(app.code_action_selected, 1);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.code_action_selected, 2);
        assert!(app.overlay.as_ref().unwrap().1[2].starts_with('>'));
        app.handle_key(key(KeyCode::Char('k')));
        app.handle_key(key(KeyCode::Up));
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.code_action_selected, 0);
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.current.b(app.outline()), "a\nB\nc\n");
    }

    #[test]
    fn a_code_action_offered_before_an_edit_is_refused() {
        let mut app = app("a\nb\n");
        let list = vec![fix(&app, "first", 0, "A")];
        app.lsp_event(Event::CodeActions(list));
        app.run("close-help", 1);
        let root = app.current.clone();
        app.doc.set_body(&root, "a\nb\nc\n");
        app.run_command_line("lsp-code-action 1");
        assert!(app.message.contains("ask again"), "{}", app.message);
        assert_eq!(app.current.b(app.outline()), "a\nb\nc\n");
        app.lsp_event(Event::CodeActions(vec![]));
        assert_eq!(app.message, "no code actions here");
    }

    #[test]
    fn an_edit_a_server_sends_applies_as_one_undo_step() {
        let mut app = app("import os\n");
        let edit = BodyEdit {
            start: pos(&app, 0, 7),
            end: pos(&app, 0, 9),
            text: "sys".into(),
        };
        app.lsp_event(Event::Edit("organize".into(), Ok(vec![edit])));
        assert_eq!(app.current.b(app.outline()), "import sys\n");
        assert_eq!(app.message, "applied organize in 1 node");
        app.lsp_event(Event::Edit("organize".into(), Err("no".into())));
        assert_eq!(app.message, "organize refused: no");
    }

    #[test]
    fn an_answer_while_typing_is_not_acted_on() {
        let mut app = app("x\n");
        app.mode = Mode::Insert;
        app.buffer = Some(vec!["x\n".into()]);
        app.lsp_event(Event::Hover(vec!["doc".into()]));
        assert_eq!(app.mode, Mode::Insert);
        assert!(app.message.contains("ask again"));
    }

    #[test]
    fn references_are_cloned_under_a_found_node() {
        let mut app = app("count = 1\n");
        let root = app.current.clone();
        let other = app.doc.insert_node(&root).unwrap();
        app.doc.set_headline(&other, "user");
        app.select(root.clone());
        let gnx = |p: &leolib::Position, app: &App| p.gnx(app.outline()).to_string();
        let targets = vec![
            Target::Body(BodyPos {
                gnx: gnx(&root, &app),
                row: 0,
                col: 0,
            }),
            Target::Body(BodyPos {
                gnx: gnx(&other, &app),
                row: 3,
                col: 1,
            }),
            Target::Body(BodyPos {
                gnx: gnx(&other, &app),
                row: 5,
                col: 1,
            }),
            Target::File {
                path: "/x/y.py".into(),
                line: 1,
                col: 0,
            },
        ];
        app.gather_references(targets);
        assert_eq!(
            app.message,
            "found 2 nodes with references to count; 1 in files this outline does not hold"
        );
        let found = app.current.clone();
        assert_eq!(found.h(app.outline()), "Found 2:references to count");
        assert_eq!(found.children(app.outline()).len(), 2);
    }

    #[test]
    fn a_signature_shows_while_typing_and_goes_with_insert() {
        let mut app = app("f(1, 2)\n");
        let sig = leolsp::Signature {
            label: "f(a, b)".into(),
            active: Some(5..6),
            documentation: None,
        };
        assert_eq!(signature_line(&sig), "f(a, [b])");
        app.lsp_event(Event::Signature(Some(sig.clone())));
        assert_eq!(app.message, "f(a, [b])", "asked in NORMAL, it is a message");
        app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        app.lsp_event(Event::Signature(Some(sig.clone())));
        assert_eq!(app.signature, Some(sig));
        app.handle_key(KeyEvent::new(KeyCode::Char(')'), KeyModifiers::NONE));
        assert_eq!(app.signature, None, "a closing parenthesis ends the call");
        app.lsp_event(Event::Signature(Some(leolsp::Signature {
            label: "g()".into(),
            active: None,
            documentation: None,
        })));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.signature, None);
    }

    #[test]
    fn a_hover_opens_in_the_overlay() {
        let mut app = app("x\n");
        app.lsp_event(Event::Hover(vec!["int x".into()]));
        assert_eq!(app.mode, Mode::Help);
        assert_eq!(app.overlay, Some(("hover".into(), vec!["int x".into()])));
    }

    #[test]
    fn diagnostics_are_walked_round_the_body() {
        let mut app = app("a\nb\nc\nd\n");
        app.diagnostics = vec![diag(1, 0), diag(3, 0)];
        app.next_diagnostic(true, 1);
        assert_eq!(app.editor.cursor, (1, 0));
        assert_eq!(app.message, "W: at 1");
        app.next_diagnostic(true, 2);
        assert_eq!(app.editor.cursor, (1, 0));
        app.next_diagnostic(false, 1);
        assert_eq!(app.editor.cursor, (3, 0));
        app.diagnostics.clear();
        app.next_diagnostic(true, 1);
        assert_eq!(app.message, "no diagnostics");
    }

    #[test]
    fn the_status_lists_each_configured_server() {
        let mut app = app("x\n");
        app.show_lsp_status();
        assert!(app.overlay.as_ref().unwrap().1[0].starts_with("no language server"));
        let settings = crate::config::Config {
            servers: vec![leolsp::ServerConfig {
                language: "python".into(),
                command: "pylsp".into(),
            }],
            ..Default::default()
        };
        app.set_lsp(&settings, std::sync::Arc::new(|| {}));
        app.show_lsp_status();
        let (name, lines) = app.overlay.clone().unwrap();
        assert_eq!(name, "language servers");
        assert!(
            lines[0].starts_with("python: pylsp  (not started"),
            "{}",
            lines[0]
        );
        assert_eq!(lines.last().unwrap(), "nothing logged");
    }

    #[test]
    fn a_restart_tries_a_failed_server_again() {
        let mut app = app("@language python\nx = 1\n");
        app.run_command_line("lsp-restart");
        assert!(app.message.contains("lsp-python"), "{}", app.message);
        let settings = crate::config::Config {
            servers: vec![leolsp::ServerConfig {
                language: "python".into(),
                command: "/nonexistent/leolsp-server".into(),
            }],
            ..Default::default()
        };
        app.set_lsp(&settings, std::sync::Arc::new(|| {}));
        app.poll();
        assert_eq!(app.servers(), Some(Servers::Failed));
        app.run_command_line("lsp-restart");
        assert_eq!(app.message, "language servers restarted");
        assert_eq!(app.servers(), Some(Servers::Idle));
        // The next poll starts it again, and it fails again.
        app.poll();
        assert_eq!(app.servers(), Some(Servers::Failed));
    }

    #[test]
    fn without_a_server_a_request_says_how_to_name_one() {
        let mut app = app("x\n");
        app.lsp_request(Request::Hover);
        assert!(app.message.contains("lsp-python"));
        assert!(!app.poll());
    }
}
