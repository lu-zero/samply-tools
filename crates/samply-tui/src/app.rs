//! The terminal app: what is on screen and what a key does.
//!
//! The state machine is separate from the terminal so it can be tested
//! without one: [`App::key`] handles one event and [`App::draw`] paints into
//! any ratatui backend, including the test backend.

use std::path::PathBuf;

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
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
    /// The caller tree as weighted bars.
    Flame,
}

/// One line of the flattened tree.
#[derive(Clone)]
struct TreeLine {
    depth: usize,
    name: String,
    self_weight: Weight,
    total_weight: Weight,
}

/// The selected line, whatever the view calls it.
struct Selection<'a> {
    name: &'a str,
    self_weight: Weight,
    total_weight: Weight,
    /// Only the rows are aggregated from samples; a tree node has no count.
    samples: Option<u64>,
}

/// The body of the screen: one variant per view, each owning its content and
/// its own selection. All three are kept, so switching views never loses
/// where you were.
enum Body {
    Rows {
        rows: Vec<Row>,
        table: TableState,
    },
    Tree {
        lines: Vec<TreeLine>,
        table: TableState,
    },
    Flame {
        lines: Vec<TreeLine>,
        table: TableState,
    },
}

impl Body {
    /// How many lines this body has.
    fn len(&self) -> usize {
        match self {
            Body::Rows { rows, .. } => rows.len(),
            Body::Tree { lines, .. } | Body::Flame { lines, .. } => lines.len(),
        }
    }

    /// This view's selection and scroll offset.
    fn table(&self) -> &TableState {
        match self {
            Body::Rows { table, .. } | Body::Tree { table, .. } | Body::Flame { table, .. } => {
                table
            }
        }
    }

    /// This view's selection and scroll offset, to move.
    fn table_mut(&mut self) -> &mut TableState {
        match self {
            Body::Rows { table, .. } | Body::Tree { table, .. } | Body::Flame { table, .. } => {
                table
            }
        }
    }

    /// The line under the cursor, when there is one.
    fn selected(&self) -> Option<Selection<'_>> {
        let index = self.table().selected().unwrap_or(0);
        match self {
            Body::Rows { rows, .. } => rows.get(index).map(|row| Selection {
                name: &row.name,
                self_weight: row.self_weight,
                total_weight: row.total_weight,
                samples: Some(row.samples),
            }),
            Body::Tree { lines, .. } | Body::Flame { lines, .. } => {
                lines.get(index).map(|line| Selection {
                    name: &line.name,
                    self_weight: line.self_weight,
                    total_weight: line.total_weight,
                    samples: None,
                })
            }
        }
    }

    /// Put the flattened caller tree in both tree-shaped views.
    fn set_tree(&mut self, lines: Vec<TreeLine>) {
        self.tree_lines_mut().clone_from(&lines);
        if let Body::Tree { table, .. } | Body::Flame { table, .. } = self {
            *table = TableState::default();
        }
    }

    /// The lines of a tree-shaped view, to replace them.
    fn tree_lines_mut(&mut self) -> &mut Vec<TreeLine> {
        match self {
            Body::Rows { .. } => unreachable!("rows do not hold tree lines"),
            Body::Tree { lines, .. } | Body::Flame { lines, .. } => lines,
        }
    }
}

/// Every view's body, kept alive at once.
struct Bodies {
    rows: Body,
    tree: Body,
    flame: Body,
}

impl Bodies {
    fn new() -> Self {
        Self {
            rows: Body::Rows {
                rows: Vec::new(),
                table: TableState::default(),
            },
            tree: Body::Tree {
                lines: Vec::new(),
                table: TableState::default(),
            },
            flame: Body::Flame {
                lines: Vec::new(),
                table: TableState::default(),
            },
        }
    }

    fn get(&self, view: View) -> &Body {
        match view {
            View::Rows => &self.rows,
            View::Tree => &self.tree,
            View::Flame => &self.flame,
        }
    }

    fn get_mut(&mut self, view: View) -> &mut Body {
        match view {
            View::Rows => &mut self.rows,
            View::Tree => &mut self.tree,
            View::Flame => &mut self.flame,
        }
    }
}

/// Everything the screen shows and everything a key changes.
pub struct App {
    path: PathBuf,
    profile: Profile,
    symbols: Symbols,
    /// The query the rows were folded with; `limit` is never set, the screen
    /// scrolls instead.
    query: Query,
    /// Every view's content and selection.
    bodies: Bodies,
    /// Which body is on screen.
    view: View,
    /// Where `f` came from, so it can go back.
    previous_view: View,
    /// Whether the tree lines are stale and must be rebuilt on next use.
    tree_dirty: bool,
    unit: Unit,
    total: Weight,
    sample_count: u64,
    /// How many lines fit, learned while drawing.
    viewport: usize,
    /// Whether the selected line's details are shown.
    details: bool,
    /// The filter line being typed, when `/` was pressed.
    editing: Option<String>,
    /// The filters before each zoom, so Esc can pop back.
    history: Vec<Option<Filter>>,
    /// A one-line note: a bad filter, a reload, the keys.
    message: Option<String>,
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
            bodies: Bodies::new(),
            view: View::Rows,
            previous_view: View::Rows,
            tree_dirty: true,
            viewport: 10,
            details: false,
            editing: None,
            history: Vec::new(),
            message: None,
        };
        app.reload();
        app
    }

    /// The body on screen.
    fn body(&self) -> &Body {
        self.bodies.get(self.view)
    }

    /// The body on screen, to change.
    fn body_mut(&mut self) -> &mut Body {
        self.bodies.get_mut(self.view)
    }

    /// The selected index in the body on screen.
    fn selected(&self) -> usize {
        self.body().table().selected().unwrap_or(0)
    }

    /// The first line shown in the body on screen.
    fn offset(&self) -> usize {
        self.body().table().offset()
    }

    /// Fold again after the query changed.
    fn reload(&mut self) {
        match query::rows(&self.profile, &self.symbols, &self.query) {
            Ok(rows) => {
                self.bodies.rows = Body::Rows {
                    rows,
                    table: TableState::default(),
                };
                self.message = None;
            }
            Err(error) => {
                self.bodies.rows = Body::Rows {
                    rows: Vec::new(),
                    table: TableState::default(),
                };
                self.message = Some(error.to_string());
            }
        }
        self.tree_dirty = true;
        if matches!(self.view, View::Tree | View::Flame) {
            self.ensure_tree();
        }
    }

    /// Expand the caller tree once, if it is stale, into both tree-shaped
    /// views. Drawing never builds it.
    fn ensure_tree(&mut self) {
        if !self.tree_dirty {
            return;
        }
        match query::tree(
            &self.profile,
            &self.symbols,
            &self.query,
            Direction::Callers,
            TREE_DEPTH,
        ) {
            Ok(Tree { roots }) => {
                let mut lines = Vec::new();
                flatten(&roots, 0, &mut lines);
                self.bodies.tree.set_tree(lines.clone());
                self.bodies.flame.set_tree(lines);
                self.tree_dirty = false;
                self.message = None;
            }
            Err(error) => {
                self.bodies.tree.set_tree(Vec::new());
                self.bodies.flame.set_tree(Vec::new());
                self.tree_dirty = false;
                self.message = Some(error.to_string());
            }
        }
    }

    /// Show `view`, building the tree if it is the first time or it is stale.
    fn show(&mut self, view: View) {
        self.view = view;
        if matches!(view, View::Tree | View::Flame) {
            self.ensure_tree();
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
            KeyCode::Char('j') | KeyCode::Down => self.select(self.selected() + 1),
            KeyCode::Char('k') | KeyCode::Up => self.select(self.selected().saturating_sub(1)),
            KeyCode::PageDown => self.select(self.selected() + self.viewport.max(1)),
            KeyCode::PageUp => self.select(self.selected().saturating_sub(self.viewport.max(1))),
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
                let next = match self.view {
                    View::Rows => View::Tree,
                    View::Tree | View::Flame => View::Rows,
                };
                self.show(next);
            }
            KeyCode::Char('f') => {
                let next = match self.view {
                    View::Flame => self.previous_view,
                    view => {
                        self.previous_view = view;
                        View::Flame
                    }
                };
                self.show(next);
            }
            KeyCode::Char('d') => self.details = !self.details,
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
        let Some(name) = self.body().selected().map(|line| line.name.to_owned()) else {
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

    /// Select a line in the current view, clamped, and scroll it into view.
    fn select(&mut self, index: usize) {
        let last = self.body().len().saturating_sub(1);
        let viewport = self.viewport;
        let offset = self.offset();
        let table = self.body_mut().table_mut();
        let selected = index.min(last);
        table.select(Some(selected));
        if selected < offset {
            *table.offset_mut() = selected;
        }
        if viewport > 0 && selected >= offset + viewport {
            *table.offset_mut() = selected + 1 - viewport;
        }
    }

    /// The selected line as one line: name, self, total, and their shares.
    fn details_text(&self) -> Option<String> {
        let line = self.body().selected()?;
        let self_share = line.self_weight.share_of(self.total) * 100.0;
        let total_share = line.total_weight.share_of(self.total) * 100.0;
        let mut text = format!(
            "{}  self {:.1} {} ({:.1}%)  total {:.1} {} ({:.1}%)",
            line.name,
            line.self_weight.get(),
            self.unit,
            self_share,
            line.total_weight.get(),
            self.unit,
            total_share,
        );
        if let Some(samples) = line.samples {
            text.push_str(&format!("  samples {samples}"));
        }
        Some(text)
    }

    /// Paint the whole screen.
    pub fn draw(&mut self, frame: &mut Frame) {
        let details_height = u16::from(self.details);
        let [header, body, details, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(details_height),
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
        // a bordered table spends two lines on the border and one on its
        // header, while the flame view has no header row.
        self.viewport = match self.view {
            View::Rows | View::Tree => body.height.saturating_sub(3) as usize,
            View::Flame => body.height.saturating_sub(2) as usize,
        };
        self.select(self.selected());

        let unit = self.unit;
        let total = self.total;
        match self.bodies.get_mut(self.view) {
            Body::Rows { rows, table } => {
                let rows: Vec<TableRow> = rows
                    .iter()
                    .map(|row| {
                        TableRow::new([
                            Cell::from(format!("{:.1}", row.self_weight.get())),
                            Cell::from(format!("{:.1}%", row.self_share(total) * 100.0)),
                            Cell::from(format!("{:.1}", row.total_weight.get())),
                            Cell::from(format!("{:.1}%", row.total_share(total) * 100.0)),
                            Cell::from(row.samples.to_string()),
                            Cell::from(row.name.clone()),
                        ])
                    })
                    .collect();
                let widths = vec![
                    Constraint::Length(9),
                    Constraint::Length(6),
                    Constraint::Length(9),
                    Constraint::Length(6),
                    Constraint::Length(7),
                    Constraint::Min(10),
                ];
                let headers = vec![
                    format!("self {unit}"),
                    "self%".to_owned(),
                    format!("total {unit}"),
                    "total%".to_owned(),
                    "samples".to_owned(),
                    "name".to_owned(),
                ];
                draw_table(frame, body, rows, widths, headers, table);
            }
            Body::Tree { lines, table } => {
                let rows: Vec<TableRow> = lines
                    .iter()
                    .map(|line| {
                        TableRow::new([
                            Cell::from(format!("{:.1}", line.total_weight.get())),
                            Cell::from(format!("{:.1}", line.self_weight.get())),
                            Cell::from(format!("{}{}", "  ".repeat(line.depth), line.name)),
                        ])
                    })
                    .collect();
                let widths = vec![
                    Constraint::Length(9),
                    Constraint::Length(9),
                    Constraint::Min(10),
                ];
                let headers = vec![
                    format!("total {unit}"),
                    format!("self {unit}"),
                    "name (callers first)".to_owned(),
                ];
                draw_table(frame, body, rows, widths, headers, table);
            }
            Body::Flame { lines, table } => draw_flame(frame, body, lines, table),
        }

        if self.details {
            let text = self.details_text().unwrap_or_default();
            frame.render_widget(Paragraph::new(text), details);
        }

        let status = match &self.editing {
            Some(text) => format!("filter: {text}▏  (Enter applies, Esc cancels)"),
            None => self.message.clone().unwrap_or_else(|| {
                "q quit  s sort  a group  t rows/tree  f flame  d details  / filter  r reset  \
                 Enter zoom  Esc back  j/k move"
                    .to_owned()
            }),
        };
        frame.render_widget(Paragraph::new(status), footer);
    }
}

/// One table, highlighted on its view's own selection.
fn draw_table(
    frame: &mut Frame,
    area: Rect,
    rows: Vec<TableRow>,
    widths: Vec<Constraint>,
    headers: Vec<String>,
    table_state: &mut TableState,
) {
    let table = Table::new(rows, widths)
        .header(TableRow::new(headers))
        .block(Block::bordered())
        .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(table, area, table_state);
}

/// The caller tree as bars, one line per node.
///
/// A bar's width is its share of the roots' total, over the width left after
/// the depth indent. The name is written on the bar when it fits.
fn draw_flame(frame: &mut Frame, area: Rect, lines: &[TreeLine], table: &mut TableState) {
    let block = Block::bordered().title("flame (callers first)");
    let inner = block.inner(area);

    let root_total = Weight::new(
        lines
            .iter()
            .filter(|line| line.depth == 0)
            .map(|line| line.total_weight.get())
            .sum(),
    );
    let selected = table
        .selected()
        .unwrap_or(0)
        .min(lines.len().saturating_sub(1));
    table.select(Some(selected));

    let mut text: Vec<Line> = Vec::new();
    let first = table.offset();
    for (index, line) in lines
        .iter()
        .enumerate()
        .skip(first)
        .take(inner.height as usize)
    {
        let indent = line.depth.min(inner.width as usize);
        let available = inner.width.saturating_sub(indent as u16);
        let width = flame_width(line.total_weight, root_total, available);
        let name = line.name.chars().count() as u16;
        let bar = if width > 0 && name <= width {
            format!(
                "{}{}",
                line.name,
                "█".repeat(width.saturating_sub(name) as usize)
            )
        } else {
            "█".repeat(width as usize)
        };
        let content = format!("{}{bar}", " ".repeat(indent));
        let style = if index == selected {
            Style::new().add_modifier(Modifier::REVERSED)
        } else {
            Style::new()
        };
        text.push(Line::from(Span::styled(content, style)));
    }
    frame.render_widget(Paragraph::new(text).block(block), area);
}

/// `total`'s share of `root_total`, in cells of `available`.
fn flame_width(total: Weight, root_total: Weight, available: u16) -> u16 {
    let width = (total.share_of(root_total) * f64::from(available)).round();
    // The share is at most one for a tree, but a filter can make a child
    // larger than the summed roots it was flattened from.
    width.clamp(0.0, f64::from(available)) as u16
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

    fn rows(app: &App) -> &[Row] {
        match app.bodies.get(View::Rows) {
            Body::Rows { rows, .. } => rows,
            _ => unreachable!("rows body"),
        }
    }

    fn tree_lines(app: &App) -> &[TreeLine] {
        match app.bodies.get(View::Tree) {
            Body::Tree { lines, .. } => lines,
            _ => unreachable!("tree body"),
        }
    }

    fn selected_name(app: &App) -> String {
        app.body()
            .selected()
            .map(|line| line.name.to_owned())
            .unwrap()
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
        let first = rows(&app)[0].name.clone();
        assert!(!press(&mut app, KeyCode::Char('s')));
        assert_eq!(app.query.sort, SortKey::SelfTime);
        // main has no self, so it cannot stay first under a self sort.
        assert_ne!(rows(&app)[0].name, first, "main has no self time");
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
        assert_eq!(rows(&app).len(), 1, "{:?}", rows(&app));
        assert_eq!(rows(&app)[0].name, "idle");
        press(&mut app, KeyCode::Char('r'));
        assert!(rows(&app).len() > 1);
    }

    #[test]
    fn a_bad_filter_is_reported_and_the_old_rows_stay() {
        let mut app = app();
        let before = rows(&app).len();
        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Char('('));
        press(&mut app, KeyCode::Enter);
        assert_eq!(rows(&app).len(), before);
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
        let name = rows(&app)[0].name.clone();
        assert!(!press(&mut app, KeyCode::Enter));
        assert_eq!(rows(&app).len(), 1, "{:?}", rows(&app));
        assert_eq!(rows(&app)[0].name, name);
        assert!(!press(&mut app, KeyCode::Esc));
        assert!(rows(&app).len() > 1);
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
        let lines = tree_lines(&app);
        let idle = lines.iter().position(|line| line.name == "idle").unwrap();
        let depth = lines[idle].depth;
        assert!(
            lines[idle + 1..]
                .iter()
                .take_while(|line| line.depth > depth)
                .any(|line| line.name == "main" && line.depth == depth + 1),
            "{:?}",
            lines.iter().map(|l| (&l.name, l.depth)).collect::<Vec<_>>()
        );
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.view, View::Rows);
    }

    #[test]
    fn a_tree_line_zooms_and_esc_pops() {
        let mut app = app();
        press(&mut app, KeyCode::Char('t'));
        let name = tree_lines(&app)[0].name.clone();
        assert!(!press(&mut app, KeyCode::Enter));
        assert_eq!(tree_lines(&app)[0].name, name);
        assert!(tree_lines(&app)[0].total_weight.get() > 0.0);
        assert!(!press(&mut app, KeyCode::Esc));
        assert!(app.history.is_empty());
    }

    #[test]
    fn a_toggle_keeps_each_views_selection() {
        let mut app = app();
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.selected(), 1, "rows moved");
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.selected(), 0, "the tree starts at the top");
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.selected(), 1, "the tree moved");
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.selected(), 1, "the rows kept their own selection");
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.selected(), 1, "and the tree kept its own");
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
        assert!(!rows(&app).is_empty(), "a dso zoom keeps its own frames");
    }

    #[test]
    fn esc_undoes_a_manual_filter_before_it_leaves_a_zoom() {
        let mut app = app();
        press(&mut app, KeyCode::Char('/'));
        for c in "name == \"idle\"".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);
        assert_eq!(rows(&app).len(), 1);
        press(&mut app, KeyCode::Esc);
        assert!(rows(&app).len() > 1, "the manual filter is undone");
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
    fn flame_bars_are_proportional_to_their_weight() {
        assert_eq!(flame_width(Weight::new(5.0), Weight::new(10.0), 100), 50);
        assert_eq!(flame_width(Weight::new(10.0), Weight::new(10.0), 100), 100);
        assert_eq!(flame_width(Weight::ZERO, Weight::new(10.0), 100), 0);
        assert_eq!(
            flame_width(Weight::new(20.0), Weight::new(10.0), 100),
            100,
            "a bar never overflows its width"
        );

        let mut app = app();
        press(&mut app, KeyCode::Char('f'));
        let root_total: f64 = tree_lines(&app)
            .iter()
            .filter(|line| line.depth == 0)
            .map(|line| line.total_weight.get())
            .sum();
        assert!(root_total > 0.0);
        let text = screen(&mut app, 80, 20);
        assert!(text.contains('█'), "the flame draws bars: {text}");
    }

    #[test]
    fn details_describe_the_selected_line_in_every_view() {
        let mut app = app();
        for view in [View::Rows, View::Tree, View::Flame] {
            match view {
                View::Rows => {}
                View::Tree => {
                    press(&mut app, KeyCode::Char('t'));
                }
                View::Flame => {
                    press(&mut app, KeyCode::Char('f'));
                }
            }
            assert_eq!(app.view, view);
            assert!(!app.details);
            press(&mut app, KeyCode::Char('d'));
            let name = selected_name(&app);
            let details = app.details_text().unwrap();
            assert!(details.contains(&name), "{view:?}: {details}");
            assert!(details.contains("self "), "{view:?}: {details}");
            assert!(details.contains("total "), "{view:?}: {details}");
            assert_eq!(
                details.contains("samples "),
                view == View::Rows,
                "{view:?}: {details}"
            );
            let text = screen(&mut app, 120, 16);
            assert!(text.contains(&name), "{view:?}: {text}");
            press(&mut app, KeyCode::Char('d'));
            assert!(!app.details);
        }
    }

    #[test]
    fn every_view_draws_the_fixture() {
        let mut app = app();
        assert!(screen(&mut app, 100, 16).contains("name"));
        press(&mut app, KeyCode::Char('t'));
        assert!(screen(&mut app, 100, 16).contains("callers first"));
        press(&mut app, KeyCode::Char('f'));
        assert!(screen(&mut app, 100, 16).contains("flame"));
    }

    #[test]
    fn a_tiny_terminal_draws_every_view_without_panicking() {
        let mut app = app();
        press(&mut app, KeyCode::Char('d'));
        for view in [View::Rows, View::Tree, View::Flame] {
            match view {
                View::Rows => {}
                View::Tree => {
                    press(&mut app, KeyCode::Char('t'));
                }
                View::Flame => {
                    press(&mut app, KeyCode::Char('f'));
                }
            }
            for (width, height) in [(3, 4), (1, 1), (0, 0)] {
                let _ = screen(&mut app, width, height);
            }
        }
    }

    #[test]
    fn a_long_name_does_not_panic() {
        let mut app = app();
        if let Body::Rows { rows, .. } = &mut app.bodies.rows {
            rows[0].name = "x".repeat(300);
        }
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

        assert!(rows(&app).is_empty());
        assert!(!press(&mut app, KeyCode::Char('j')));
        assert_eq!(app.selected(), 0);
        assert!(!press(&mut app, KeyCode::Enter), "nothing to zoom");
        let _ = screen(&mut app, 40, 8);
        press(&mut app, KeyCode::Char('t'));
        let _ = screen(&mut app, 40, 8);
        press(&mut app, KeyCode::Char('f'));
        let _ = screen(&mut app, 40, 8);
    }

    #[test]
    fn selection_scrolls_into_the_window() {
        let mut app = app();
        app.viewport = 1;
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.selected(), 1);
        assert_eq!(app.offset(), 1);
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.selected(), 0);
        assert_eq!(app.offset(), 0);
    }
}
