//! The terminal app: what is on screen and what a key does.
//!
//! The state machine is separate from the terminal so it can be tested
//! without one: [`App::key`] handles one event and [`App::draw`] paints into
//! any ratatui backend, including the test backend.

use std::path::PathBuf;

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, Cell, Paragraph, Row as TableRow, Table, TableState};

use samply_profile::profile::{Profile, Row, Unit, Weight};
use samply_profile::query;
use samply_profile::query::{Direction, Filter, GroupBy, Query, SortKey, Tree, TreeNode};
use samply_profile::symbols::Symbols;

/// How many levels a tree view expands.
const TREE_DEPTH: usize = 8;

/// What the body shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    /// The flat, grouped table.
    Rows,
    /// The caller tree, flattened for navigation.
    Tree,
}

/// One line of the flattened tree.
struct TreeLine {
    depth: usize,
    name: String,
    self_weight: Weight,
    total_weight: Weight,
}

/// Everything the screen shows and everything a key changes.
pub struct App {
    path: PathBuf,
    profile: Profile,
    symbols: Symbols,
    /// The query the rows were folded with; `limit` is never set, the screen
    /// scrolls instead.
    query: Query,
    rows: Vec<Row>,
    unit: Unit,
    total: Weight,
    sample_count: u64,
    /// The selected row in `rows`.
    selected: usize,
    /// The first visible row.
    offset: usize,
    /// How many rows fit, learned while drawing.
    viewport: usize,
    /// The filter line being typed, when `/` was pressed.
    editing: Option<String>,
    /// The filters before each zoom, so Esc can pop back.
    history: Vec<Option<Filter>>,
    /// A one-line note: a bad filter, a reload, the keys.
    message: Option<String>,
    /// Which body is on screen.
    view: View,
    /// The caller tree of the current query, flattened, when `view` is Tree.
    tree: Vec<TreeLine>,
}

impl App {
    /// An app over `profile`, with the default query.
    pub fn new(path: PathBuf, profile: Profile, symbols: Symbols) -> Self {
        let mut app = Self {
            path,
            unit: profile.unit(),
            total: profile.total_weight(),
            sample_count: profile.sample_count(),
            profile,
            symbols,
            query: Query::default(),
            rows: Vec::new(),
            selected: 0,
            offset: 0,
            viewport: 10,
            editing: None,
            history: Vec::new(),
            message: None,
            view: View::Rows,
            tree: Vec::new(),
        };
        app.reload();
        app
    }

    /// Fold again after the query changed.
    fn reload(&mut self) {
        match query::rows(&self.profile, &self.symbols, &self.query) {
            Ok(rows) => {
                self.rows = rows;
                self.selected = 0;
                self.offset = 0;
                self.message = None;
            }
            Err(error) => {
                self.rows.clear();
                self.message = Some(error.to_string());
            }
        }
        if self.view == View::Tree {
            self.rebuild_tree();
        }
    }

    /// Expand the caller tree of the current query for the tree view.
    fn rebuild_tree(&mut self) {
        match query::tree(
            &self.profile,
            &self.symbols,
            &self.query,
            Direction::Callers,
            TREE_DEPTH,
        ) {
            Ok(Tree { roots }) => {
                self.tree.clear();
                flatten(&roots, 0, &mut self.tree);
            }
            Err(error) => {
                self.tree.clear();
                self.message = Some(error.to_string());
            }
        }
    }

    /// How many lines the body has.
    fn len(&self) -> usize {
        match self.view {
            View::Rows => self.rows.len(),
            View::Tree => self.tree.len(),
        }
    }

    /// The name of the selected line, in either view.
    fn selected_name(&self) -> Option<&str> {
        match self.view {
            View::Rows => self.rows.get(self.selected).map(|row| row.name.as_str()),
            View::Tree => self.tree.get(self.selected).map(|line| line.name.as_str()),
        }
    }

    /// Handle one key. Returns true when the app should exit.
    pub fn key(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return false;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return true;
        }

        // The filter line takes the keys it needs first.
        if let Some(text) = self.editing.as_mut() {
            match key.code {
                KeyCode::Enter => {
                    let typed = text.trim().to_owned();
                    self.editing = None;
                    self.set_filter(&typed);
                }
                KeyCode::Esc => {
                    self.editing = None;
                    self.message = None;
                }
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char(c) => text.push(c),
                _ => {}
            }
            return false;
        }

        match key.code {
            KeyCode::Char('q') => return true,
            KeyCode::Esc => {
                // Leaving a zoom goes back one level; at the top it quits.
                if let Some(previous) = self.history.pop() {
                    self.query.filter = previous;
                    self.reload();
                } else {
                    return true;
                }
            }
            KeyCode::Enter => self.zoom(),
            KeyCode::Char('j') | KeyCode::Down => self.select(self.selected + 1),
            KeyCode::Char('k') | KeyCode::Up => self.select(self.selected.saturating_sub(1)),
            KeyCode::PageDown => self.select(self.selected + self.viewport.max(1)),
            KeyCode::PageUp => self.select(self.selected.saturating_sub(self.viewport.max(1))),
            KeyCode::Home | KeyCode::Char('g') => self.select(0),
            KeyCode::End => self.select(usize::MAX),
            KeyCode::Char('s') => {
                self.query.sort = match self.query.sort {
                    SortKey::Total => SortKey::SelfTime,
                    SortKey::SelfTime => SortKey::Samples,
                    SortKey::Samples => SortKey::Name,
                    SortKey::Name => SortKey::Total,
                };
                self.reload();
            }
            KeyCode::Char('a') => {
                self.query.group_by = match self.query.group_by {
                    GroupBy::Symbol => GroupBy::Dso,
                    GroupBy::Dso => GroupBy::Thread,
                    GroupBy::Thread => GroupBy::Process,
                    GroupBy::Process => GroupBy::Category,
                    GroupBy::Category => GroupBy::Symbol,
                };
                self.reload();
            }
            KeyCode::Char('t') => {
                self.view = match self.view {
                    View::Rows => View::Tree,
                    View::Tree => View::Rows,
                };
                self.selected = 0;
                self.offset = 0;
                if self.view == View::Tree {
                    self.rebuild_tree();
                }
            }
            KeyCode::Char('/') => {
                self.editing = Some(String::new());
                self.message = None;
            }
            KeyCode::Char('r') => {
                self.query.filter = None;
                self.history.clear();
                self.reload();
            }
            _ => {}
        }
        false
    }

    /// Keep only the selected line's value, remembering where to pop back to.
    ///
    /// The field follows the grouping: a row grouped by thread holds a thread
    /// name, and filtering it as `name` would select the wrong frames (or
    /// none).
    fn zoom(&mut self) {
        let Some(name) = self.selected_name().map(str::to_owned) else {
            return;
        };
        let field = match self.query.group_by {
            GroupBy::Symbol => "name",
            GroupBy::Dso => "dso",
            GroupBy::Thread => "thread",
            GroupBy::Process => "process",
            GroupBy::Category => "category",
        };
        match Filter::parse(&format!("{field} == \"{}\"", escape(&name))) {
            Ok(filter) => self.apply_filter(Some(filter)),
            Err(error) => self.message = Some(error.to_string()),
        }
    }

    /// Apply a filter, pushing the one it replaces so Esc can undo it.
    fn apply_filter(&mut self, filter: Option<Filter>) {
        if self.query.filter == filter {
            return;
        }
        self.history.push(self.query.filter.clone());
        self.query.filter = filter;
        self.reload();
    }

    /// Parse and apply a filter line, keeping the old one on a syntax error.
    fn set_filter(&mut self, text: &str) {
        if text.is_empty() {
            self.apply_filter(None);
            return;
        }
        match Filter::parse(text) {
            Ok(filter) => self.apply_filter(Some(filter)),
            Err(error) => self.message = Some(error.to_string()),
        }
    }

    /// Select a row, clamped, and scroll it into view.
    fn select(&mut self, index: usize) {
        let last = self.len().saturating_sub(1);
        self.selected = index.min(last);
        if self.selected < self.offset {
            self.offset = self.selected;
        }
        if self.viewport > 0 && self.selected >= self.offset + self.viewport {
            self.offset = self.selected + 1 - self.viewport;
        }
    }

    /// Paint the whole screen.
    pub fn draw(&mut self, frame: &mut Frame) {
        let [header, body, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        let file = self
            .path
            .file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or_default();
        let filter = self
            .query
            .filter
            .as_ref()
            .map(|filter| format!("  filter: {}", filter.as_str()))
            .unwrap_or_default();
        let title = format!(
            "{file}  {} samples  {} {}  sort: {}  group: {}{filter}",
            self.sample_count,
            self.total.get(),
            self.unit,
            sort_name(self.query.sort),
            self.query.group_by.as_str(),
        );
        frame.render_widget(Paragraph::new(title), header);

        // The table needs the viewport before it can decide what to show:
        // the border takes two lines and the header one.
        self.viewport = body.height.saturating_sub(3) as usize;
        self.select(self.selected);

        let (rows, widths, headers): (Vec<TableRow>, Vec<Constraint>, Vec<String>) = match self.view
        {
            View::Rows => (
                self.rows
                    .iter()
                    .map(|row| {
                        TableRow::new([
                            Cell::from(format!("{:.1}", row.self_weight.get())),
                            Cell::from(format!("{:.1}%", row.self_share(self.total) * 100.0)),
                            Cell::from(format!("{:.1}", row.total_weight.get())),
                            Cell::from(format!("{:.1}%", row.total_share(self.total) * 100.0)),
                            Cell::from(row.samples.to_string()),
                            Cell::from(row.name.clone()),
                        ])
                    })
                    .collect(),
                vec![
                    Constraint::Length(9),
                    Constraint::Length(6),
                    Constraint::Length(9),
                    Constraint::Length(6),
                    Constraint::Length(7),
                    Constraint::Min(10),
                ],
                vec![
                    format!("self {}", self.unit),
                    "self%".to_owned(),
                    format!("total {}", self.unit),
                    "total%".to_owned(),
                    "samples".to_owned(),
                    "name".to_owned(),
                ],
            ),
            View::Tree => (
                self.tree
                    .iter()
                    .map(|line| {
                        TableRow::new([
                            Cell::from(format!("{:.1}", line.total_weight.get())),
                            Cell::from(format!("{:.1}", line.self_weight.get())),
                            Cell::from(format!("{}{}", "  ".repeat(line.depth), line.name)),
                        ])
                    })
                    .collect(),
                vec![
                    Constraint::Length(9),
                    Constraint::Length(9),
                    Constraint::Min(10),
                ],
                vec![
                    format!("total {}", self.unit),
                    format!("self {}", self.unit),
                    "name (callers first)".to_owned(),
                ],
            ),
        };
        let table = Table::new(rows, widths)
            .header(TableRow::new(headers))
            .block(Block::bordered())
            .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED));
        let mut state = TableState::default()
            .with_selected(Some(self.selected))
            .with_offset(self.offset);
        frame.render_stateful_widget(table, body, &mut state);

        let status = match &self.editing {
            Some(text) => format!("filter: {text}▏  (Enter applies, Esc cancels)"),
            None => self.message.clone().unwrap_or_else(|| {
                "q quit  s sort  a group  / filter  r reset  j/k move".to_owned()
            }),
        };
        frame.render_widget(Paragraph::new(status), footer);
    }
}

/// Depth first, parents before children, in the order the engine gave.
fn flatten(nodes: &[TreeNode], depth: usize, lines: &mut Vec<TreeLine>) {
    for node in nodes {
        lines.push(TreeLine {
            depth,
            name: node.name.clone(),
            self_weight: node.self_weight,
            total_weight: node.total_weight,
        });
        flatten(&node.children, depth + 1, lines);
    }
}

/// `text` as a double-quoted filter value: backslash and quote escaped.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\\' || c == '"' {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

fn sort_name(sort: SortKey) -> &'static str {
    match sort {
        SortKey::Total => "total",
        SortKey::SelfTime => "self",
        SortKey::Samples => "samples",
        SortKey::Name => "name",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use samply_profile::Fields;
    use samply_profile::profile::Source;
    use samply_profile::symbols;

    fn fixture() -> PathBuf {
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.pop();
        path.push("samply-profile/tests/fixtures/out.jslb");
        path
    }

    fn app() -> App {
        let source = Source::open(fixture()).unwrap();
        let mode = samply_profile::SymbolMode::None;
        let symbols = symbols::attach(&source, mode).unwrap();
        App::new(fixture(), source.profile().clone(), symbols)
    }

    fn press(app: &mut App, code: KeyCode) -> bool {
        app.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn screen(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_screen_shows_the_profile_and_its_rows() {
        let text = screen(&mut app(), 100, 12);
        assert!(text.contains("out.jslb"), "{text}");
        assert!(text.contains("8 samples"), "{text}");
        assert!(text.contains("main"), "{text}");
        assert!(text.contains("idle"), "{text}");
        assert!(text.contains("sort: total"), "{text}");
    }

    #[test]
    fn s_cycles_the_sort_and_the_rows_follow() {
        let mut app = app();
        let first = app.rows[0].name.clone();
        assert!(!press(&mut app, KeyCode::Char('s')));
        assert_eq!(app.query.sort, SortKey::SelfTime);
        // main has no self, so it cannot stay first under a self sort.
        assert_ne!(app.rows[0].name, first, "main has no self time");
        let text = screen(&mut app, 100, 12);
        assert!(text.contains("sort: self"), "{text}");
    }

    #[test]
    fn a_filter_is_typed_and_applied() {
        let mut app = app();
        press(&mut app, KeyCode::Char('/'));
        for c in "name == \"idle\"".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert!(screen(&mut app, 100, 12).contains("filter: name"));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.rows.len(), 1, "{:?}", app.rows);
        assert_eq!(app.rows[0].name, "idle");
        press(&mut app, KeyCode::Char('r'));
        assert!(app.rows.len() > 1);
    }

    #[test]
    fn a_bad_filter_is_reported_and_the_old_rows_stay() {
        let mut app = app();
        let before = app.rows.len();
        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Char('('));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.rows.len(), before);
        assert!(app.message.is_some());
    }

    #[test]
    fn q_quits_and_esc_leaves_the_filter_line_first() {
        let mut app = app();
        assert!(!press(&mut app, KeyCode::Char('/')));
        assert!(!press(&mut app, KeyCode::Esc));
        assert!(app.editing.is_none());
        assert!(press(&mut app, KeyCode::Char('q')));
    }

    #[test]
    fn enter_zooms_into_the_selected_frame_and_esc_pops() {
        let mut app = app();
        let name = app.rows[0].name.clone();
        assert!(!press(&mut app, KeyCode::Enter));
        assert_eq!(app.rows.len(), 1, "{:?}", app.rows);
        assert_eq!(app.rows[0].name, name);
        assert!(!press(&mut app, KeyCode::Esc));
        assert!(app.rows.len() > 1);
        // At the top level Esc quits.
        assert!(press(&mut app, KeyCode::Esc));
    }

    #[test]
    fn a_name_with_quotes_is_escaped_into_a_filter_that_parses_back() {
        let name = "weird \" name\\here";
        assert_eq!(escape(name), "weird \\\" name\\\\here");
        let filter = Filter::parse(&format!("name == \"{}\"", escape(name))).unwrap();
        assert!(filter.matches(Fields {
            name,
            dso: "",
            thread: "",
            process: "",
            category: "",
        }));
    }

    #[test]
    fn t_toggles_to_the_caller_tree_and_back() {
        let mut app = app();
        assert!(!press(&mut app, KeyCode::Char('t')));
        assert_eq!(app.view, View::Tree);
        let text = screen(&mut app, 100, 16);
        assert!(text.contains("callers first"), "{text}");
        // idle is a leaf, so its caller main sits directly under it.
        let idle = app
            .tree
            .iter()
            .position(|line| line.name == "idle")
            .unwrap();
        let depth = app.tree[idle].depth;
        assert!(
            app.tree[idle + 1..]
                .iter()
                .take_while(|line| line.depth > depth)
                .any(|line| line.name == "main" && line.depth == depth + 1),
            "{:?}",
            app.tree
                .iter()
                .map(|l| (&l.name, l.depth))
                .collect::<Vec<_>>()
        );
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.view, View::Rows);
    }

    #[test]
    fn a_tree_line_zooms_and_esc_pops() {
        let mut app = app();
        press(&mut app, KeyCode::Char('t'));
        let name = app.tree[0].name.clone();
        assert!(!press(&mut app, KeyCode::Enter));
        assert_eq!(app.tree[0].name, name);
        assert!(app.tree[0].total_weight.get() > 0.0);
        assert!(!press(&mut app, KeyCode::Esc));
        assert!(app.history.is_empty());
    }

    #[test]
    fn switching_views_starts_at_the_top() {
        let mut app = app();
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.selected, 1);
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.selected, 0, "switching views starts at the top");
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.selected, 1);
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn zoom_follows_the_grouping() {
        let mut app = app();
        // Grouped by dso, the selected line is a library name.
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.query.group_by, GroupBy::Dso);
        press(&mut app, KeyCode::Enter);
        let filter = app.query.filter.as_ref().unwrap().as_str().to_owned();
        assert!(filter.starts_with("dso == "), "{filter}");
        assert!(!app.rows.is_empty(), "a dso zoom keeps its own frames");
    }

    #[test]
    fn esc_undoes_a_manual_filter_before_it_leaves_a_zoom() {
        let mut app = app();
        press(&mut app, KeyCode::Char('/'));
        for c in "name == \"idle\"".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.rows.len(), 1);
        press(&mut app, KeyCode::Esc);
        assert!(app.rows.len() > 1, "the manual filter is undone");
        assert!(app.query.filter.is_none());
        // Nothing left to undo: Esc quits.
        assert!(press(&mut app, KeyCode::Esc));
    }

    #[test]
    fn a_zoom_does_not_stack_the_same_filter() {
        let mut app = app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.history.len(), 1);
        press(&mut app, KeyCode::Esc);
        assert!(app.query.filter.is_none());
    }

    #[test]
    fn a_fixed_filter_clears_the_error_message() {
        let mut app = app();
        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Char('('));
        press(&mut app, KeyCode::Enter);
        assert!(app.message.is_some());
        press(&mut app, KeyCode::Char('r'));
        assert!(app.message.is_none());
    }

    #[test]
    fn a_tiny_terminal_and_a_long_name_do_not_panic() {
        let mut app = app();
        app.rows[0].name = "x".repeat(300);
        let _ = screen(&mut app, 3, 4);
        let _ = screen(&mut app, 1, 1);
        let _ = screen(&mut app, 0, 0);
    }

    #[test]
    fn an_empty_profile_draws_and_navigates() {
        let text = r#"{
            "shared": {
                "stackTable": {"length": 0, "prefixOffset": [], "frame": []},
                "frameTable": {"length": 0, "func": []},
                "funcTable": {"length": 0, "name": []},
                "stringArray": []
            },
            "threads": []
        }"#;
        let path = std::env::temp_dir().join(format!(
            "samply-tui-empty-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, text).unwrap();
        let source = Source::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let symbols = symbols::attach(&source, samply_profile::SymbolMode::None).unwrap();
        let mut app = App::new(path, source.profile().clone(), symbols);

        assert!(app.rows.is_empty());
        assert!(!press(&mut app, KeyCode::Char('j')));
        assert_eq!(app.selected, 0);
        assert!(!press(&mut app, KeyCode::Enter), "nothing to zoom");
        let _ = screen(&mut app, 40, 8);
    }

    #[test]
    fn selection_scrolls_into_the_window() {
        let mut app = app();
        app.viewport = 1;
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.selected, 1);
        assert_eq!(app.offset, 1);
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.selected, 0);
        assert_eq!(app.offset, 0);
    }
}
