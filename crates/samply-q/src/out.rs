//! Writing rows: aligned columns for a terminal, delimited for a pipeline,
//! JSON for a program.
//!
//! A table puts the name last, where the eye lands; a delimited format puts it
//! first, where `cut -f1` lands.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufWriter, IsTerminal, Write};
use std::path::PathBuf;

use samply_profile::{DiffRow, Error, Profile, Row, Tree, TreeNode, Unit, Weight};

use crate::cli::{ColorWhen, Global, OutputFormat};

/// Where a query's output goes.
pub struct Out {
    sink: Box<dyn Write>,
    format: OutputFormat,
    header: bool,
    /// Whether the table gets ANSI styles. Machine formats never do.
    color: bool,
}

impl Out {
    /// Write to the file in `global.output`, or to standard output.
    pub fn new(global: &Global) -> Result<Self, Error> {
        let sink: Box<dyn Write> = match &global.output {
            Some(path) => Box::new(BufWriter::new(open(path)?)),
            None => Box::new(io::stdout()),
        };
        Ok(Self {
            sink,
            format: global.format,
            header: !global.no_header,
            color: wants_color(global),
        })
    }

    /// The rows of a query on `profile`.
    pub fn rows(&mut self, rows: &[Row], profile: &Profile) -> Result<(), Error> {
        let (unit, total) = (profile.unit(), profile.total_weight());
        let text = match self.format {
            OutputFormat::Table => table_text(rows, self.header, unit, total, self.color),
            OutputFormat::Tsv => delimited_text(rows, '\t', self.header, unit),
            OutputFormat::Csv => delimited_text(rows, ',', self.header, unit),
            OutputFormat::Json => json_text(rows, unit, total)?,
        };
        self.write(text.as_bytes())
    }

    /// A call tree on `profile`.
    ///
    /// The table indents each level under its caller and keeps the numeric
    /// columns where `stat` puts them; the machine formats carry the depth as
    /// a column instead, so a script can rebuild the tree.
    pub fn tree(&mut self, tree: &Tree, profile: &Profile) -> Result<(), Error> {
        let unit = profile.unit();
        let text = match self.format {
            OutputFormat::Table => tree_table(&tree.roots, self.header, unit),
            OutputFormat::Tsv => tree_delimited(&tree.roots, '\t', self.header, unit),
            OutputFormat::Csv => tree_delimited(&tree.roots, ',', self.header, unit),
            OutputFormat::Json => tree_json(&tree.roots, unit)?,
        };
        self.write(text.as_bytes())
    }

    /// The rows of a comparison.
    ///
    /// Both profiles are passed because the two sides have their own totals:
    /// a baseline share divided by the new profile's total would be wrong
    /// whenever the two recordings lasted differently.
    pub fn diff(&mut self, rows: &[DiffRow], base: &Profile, new: &Profile) -> Result<(), Error> {
        if base.unit() != new.unit() {
            return Err(Error::Usage(format!(
                "the profiles count different units ({} and {})",
                base.unit(),
                new.unit()
            )));
        }
        let text = match self.format {
            OutputFormat::Table => diff_table(rows, self.header, new.unit()),
            OutputFormat::Tsv => diff_delimited(rows, '\t', self.header, new.unit()),
            OutputFormat::Csv => diff_delimited(rows, ',', self.header, new.unit()),
            OutputFormat::Json => {
                diff_json(rows, new.unit(), base.total_weight(), new.total_weight())?
            }
        };
        self.write(text.as_bytes())
    }

    /// Text as it came, for a format someone else defined.
    pub fn text(&mut self, text: &str) -> Result<(), Error> {
        self.write(text.as_bytes())
    }

    /// Flush, and report a failed flush.
    ///
    /// [`Drop`] cannot: a full disk or a closed pipe would leave a truncated
    /// listing behind an exit code of zero.
    pub fn finish(mut self) -> Result<(), Error> {
        self.sink.flush()?;
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.sink.write_all(bytes)?;
        Ok(())
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        // Best effort: `finish` is what reports a failure. Standard output is
        // not guaranteed to flush when the process exits.
        let _ = self.sink.flush();
    }
}

fn open(path: &PathBuf) -> Result<File, Error> {
    File::create(path).map_err(|source| Error::Io {
        path: path.clone(),
        source,
    })
}

/// `name`, then the numbers: what `cut`, `awk` and `sort` expect.
///
/// The unit is in the header rather than repeated per row, and the numbers
/// are written as short as they round-trip, because a pipeline may sort or
/// sum them: `{:.1}` would turn 0.04 ms into 0.0.
fn delimited_text(rows: &[Row], delimiter: char, header: bool, unit: Unit) -> String {
    let mut text = String::new();
    if header {
        push_field(&mut text, "name", delimiter);
        push_field(&mut text, &format!("self_{unit}"), delimiter);
        push_field(&mut text, &format!("total_{unit}"), delimiter);
        text.push_str("samples\n");
    }
    for row in rows {
        push_field(&mut text, &row.name, delimiter);
        push_field(&mut text, &number(row.self_weight.get()), delimiter);
        push_field(&mut text, &number(row.total_weight.get()), delimiter);
        text.push_str(&row.samples.to_string());
        text.push('\n');
    }
    text
}

/// A weight as a machine reads it: as short as it round-trips.
fn number(value: f64) -> String {
    value.to_string()
}

/// One line of a flattened tree: the node and how deep it sits.
struct TreeLine<'a> {
    depth: usize,
    node: &'a TreeNode,
}

/// The tree depth first, parents before children, in the order given.
fn tree_lines(roots: &[TreeNode]) -> Vec<TreeLine<'_>> {
    let mut lines = Vec::new();
    let mut stack: Vec<(usize, &TreeNode)> = roots.iter().rev().map(|node| (0, node)).collect();
    while let Some((depth, node)) = stack.pop() {
        lines.push(TreeLine { depth, node });
        for child in node.children.iter().rev() {
            stack.push((depth + 1, child));
        }
    }
    lines
}

/// Aligned columns, the name last and indented under its caller.
fn tree_table(roots: &[TreeNode], header: bool, unit: Unit) -> String {
    let lines = tree_lines(roots);

    let mut cells: Vec<[String; 3]> = Vec::with_capacity(lines.len() + 1);
    cells.push([
        format!("total ({unit})"),
        format!("self ({unit})"),
        "name".to_owned(),
    ]);
    for line in &lines {
        cells.push([
            format!("{:.1}", line.node.total_weight.get()),
            format!("{:.1}", line.node.self_weight.get()),
            format!("{}{}", "  ".repeat(line.depth), line.node.name),
        ]);
    }

    let widths: Vec<usize> = (0..2)
        .map(|column| {
            cells
                .iter()
                .map(|line| line[column].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();

    let mut text = String::new();
    for (index, line) in cells.iter().enumerate() {
        if index == 0 && !header {
            continue;
        }
        for (column, cell) in line.iter().enumerate() {
            if column < 2 {
                write!(text, "{cell:>width$}  ", width = widths[column])
                    .expect("writing to a String cannot fail");
            } else {
                text.push_str(cell);
            }
        }
        text.push('\n');
    }
    text
}

/// One line per node with the depth as its own column, so a script can
/// rebuild the tree: `name`, `depth`, then the weights.
fn tree_delimited(roots: &[TreeNode], delimiter: char, header: bool, unit: Unit) -> String {
    let mut text = String::new();
    if header {
        push_field(&mut text, "name", delimiter);
        push_field(&mut text, "depth", delimiter);
        push_field(&mut text, &format!("self_{unit}"), delimiter);
        text.push_str(&format!("total_{unit}\n"));
    }
    for line in tree_lines(roots) {
        push_field(&mut text, &line.node.name, delimiter);
        push_field(&mut text, &line.depth.to_string(), delimiter);
        push_field(&mut text, &number(line.node.self_weight.get()), delimiter);
        text.push_str(&number(line.node.total_weight.get()));
        text.push('\n');
    }
    text
}

/// The envelope of a run, then the roots with their children nested.
fn tree_json(roots: &[TreeNode], unit: Unit) -> Result<String, Error> {
    fn to_value(node: &TreeNode) -> serde_json::Value {
        serde_json::json!({
            "name": node.name,
            "self": node.self_weight.get(),
            "total": node.total_weight.get(),
            "children": node.children.iter().map(to_value).collect::<Vec<_>>(),
        })
    }
    let document = serde_json::json!({
        "unit": unit.as_str(),
        "roots": roots.iter().map(to_value).collect::<Vec<_>>(),
    });
    let mut text = serde_json::to_string_pretty(&document)
        .map_err(|error| Error::Format(error.to_string()))?;
    text.push('\n');
    Ok(text)
}

/// Aligned columns for a comparison: both sides, the signed delta, the change
/// in share as percent, then the name.
fn diff_table(rows: &[DiffRow], header: bool, unit: Unit) -> String {
    let mut cells: Vec<[String; 5]> = Vec::with_capacity(rows.len() + 1);
    cells.push([
        format!("base ({unit})"),
        format!("new ({unit})"),
        format!("delta ({unit})"),
        "change".to_owned(),
        "name".to_owned(),
    ]);
    for row in rows {
        cells.push([
            format!("{:.1}", row.base.get()),
            format!("{:.1}", row.new.get()),
            format!("{:+.1}", row.delta.get()),
            format!("{:+.1}%", row.change * 100.0),
            row.name.clone(),
        ]);
    }

    let widths: Vec<usize> = (0..4)
        .map(|column| {
            cells
                .iter()
                .map(|line| line[column].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();

    let mut text = String::new();
    for (index, line) in cells.iter().enumerate() {
        if index == 0 && !header {
            continue;
        }
        for (column, cell) in line.iter().enumerate() {
            if column < 4 {
                write!(text, "{cell:>width$}  ", width = widths[column])
                    .expect("writing to a String cannot fail");
            } else {
                text.push_str(cell);
            }
        }
        text.push('\n');
    }
    text
}

/// The comparison for a pipeline: `change` is a fraction, not percent.
fn diff_delimited(rows: &[DiffRow], delimiter: char, header: bool, unit: Unit) -> String {
    let mut text = String::new();
    if header {
        push_field(&mut text, "name", delimiter);
        push_field(&mut text, &format!("base_{unit}"), delimiter);
        push_field(&mut text, &format!("new_{unit}"), delimiter);
        push_field(&mut text, &format!("delta_{unit}"), delimiter);
        text.push_str("change\n");
    }
    for row in rows {
        push_field(&mut text, &row.name, delimiter);
        push_field(&mut text, &number(row.base.get()), delimiter);
        push_field(&mut text, &number(row.new.get()), delimiter);
        push_field(&mut text, &number(row.delta.get()), delimiter);
        text.push_str(&number(row.change));
        text.push('\n');
    }
    text
}

/// Both totals, so a share can be recomputed, and each row's change.
fn diff_json(
    rows: &[DiffRow],
    unit: Unit,
    base_total: Weight,
    new_total: Weight,
) -> Result<String, Error> {
    let rows: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            serde_json::json!({
                "name": row.name,
                "base": row.base.get(),
                "new": row.new.get(),
                "delta": row.delta.get(),
                "change": row.change,
            })
        })
        .collect();
    let document = serde_json::json!({
        "unit": unit.as_str(),
        "base_total": base_total.get(),
        "new_total": new_total.get(),
        "rows": rows,
    });
    let mut text = serde_json::to_string_pretty(&document)
        .map_err(|error| Error::Format(error.to_string()))?;
    text.push('\n');
    Ok(text)
}

/// One field, quoted when the format needs it.
///
/// A tab cannot be quoted in a tab-separated file that other tools read, so a
/// tab or a newline inside a name becomes a space there.
fn push_field(text: &mut String, field: &str, delimiter: char) {
    if delimiter == '\t' {
        text.extend(field.chars().map(|c| match c {
            '\t' | '\n' | '\r' => ' ',
            c => c,
        }));
        text.push('\t');
        return;
    }
    if field.contains([delimiter, '"', '\n', '\r']) {
        text.push('"');
        for c in field.chars() {
            if c == '"' {
                text.push('"');
            }
            text.push(c);
        }
        text.push('"');
    } else {
        text.push_str(field);
    }
    text.push(delimiter);
}

/// Aligned columns, the name last.
///
/// Color is decided after the widths are: an ANSI escape is not a column, so
/// the plain text is measured and only the written cell is wrapped.
fn table_text(rows: &[Row], header: bool, unit: Unit, total: Weight, color: bool) -> String {
    let mut lines: Vec<[String; 5]> = Vec::with_capacity(rows.len() + 1);
    let mut styles: Vec<[Option<&'static str>; 5]> = Vec::with_capacity(rows.len() + 1);
    lines.push([
        format!("self ({unit})"),
        "self%".to_owned(),
        format!("total ({unit})"),
        "samples".to_owned(),
        "name".to_owned(),
    ]);
    styles.push([Some(BOLD); 5]);
    for row in rows {
        lines.push([
            format!("{:.1}", row.self_weight.get()),
            format!("{:.1}%", row.self_share(total) * 100.0),
            format!("{:.1}", row.total_weight.get()),
            row.samples.to_string(),
            row.name.clone(),
        ]);
        styles.push([
            None,
            heat(row.self_share(total)),
            None,
            None,
            placeholder(&row.name).then_some(DIM),
        ]);
    }
    let widths: Vec<usize> = (0..4)
        .map(|column| {
            lines
                .iter()
                .map(|line| line[column].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();

    let mut text = String::new();
    for (index, line) in lines.iter().enumerate() {
        if index == 0 && !header {
            continue;
        }
        for (column, cell) in line.iter().enumerate() {
            let cell = if color {
                ansi(cell, styles[index][column])
            } else {
                cell.clone()
            };
            if column < 4 {
                let width = widths[column];
                text.push_str(&format!("{cell:>width$}"));
                text.push_str("  ");
            } else {
                text.push_str(&cell);
            }
        }
        text.push('\n');
    }
    text
}

/// Bold, dim, and the heat of a share.
const BOLD: &str = "1";
const DIM: &str = "2";

/// A style by how large a share is: the eye should find the hot rows first.
fn heat(share: f64) -> Option<&'static str> {
    if share >= 0.5 {
        Some("31") // red
    } else if share >= 0.2 {
        Some("33") // yellow
    } else if share >= 0.05 {
        Some("36") // cyan
    } else {
        None
    }
}

/// Whether a name says where a frame is rather than what it is.
fn placeholder(name: &str) -> bool {
    name == "[unknown]"
        || name.strip_prefix("0x").is_some_and(|digits| {
            !digits.is_empty() && digits.chars().all(|c| c.is_ascii_hexdigit())
        })
}

/// `cell` wrapped in `style`, or unchanged when there is none.
fn ansi(cell: &str, style: Option<&str>) -> String {
    match style {
        Some(style) => format!("\x1b[{style}m{cell}\x1b[0m"),
        None => cell.to_owned(),
    }
}

/// Whether the table should be colored.
fn wants_color(global: &Global) -> bool {
    match global.color {
        ColorWhen::Always => true,
        ColorWhen::Never => false,
        // A file is not a terminal, NO_COLOR is the user's standing answer,
        // and a dumb terminal cannot render the escapes anyway.
        ColorWhen::Auto => {
            global.output.is_none()
                && io::stdout().is_terminal()
                && std::env::var_os("NO_COLOR").is_none()
                && std::env::var_os("TERM").is_none_or(|term| term != "dumb")
        }
    }
}

/// One JSON object: the shape of the whole run, then its rows.
///
/// The envelope carries what a script needs to interpret the rows without
/// knowing the command: the unit, and the total the shares divide by. Shares
/// are fractions (0..1); the table is what renders percent.
fn json_text(rows: &[Row], unit: Unit, total: Weight) -> Result<String, Error> {
    let rows: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            serde_json::json!({
                "name": row.name,
                "self": row.self_weight.get(),
                "total": row.total_weight.get(),
                "self_share": row.self_share(total),
                "total_share": row.total_share(total),
                "samples": row.samples,
            })
        })
        .collect();
    let document = serde_json::json!({
        "unit": unit.as_str(),
        "total": total.get(),
        "rows": rows,
    });
    let mut text = serde_json::to_string_pretty(&document)
        .map_err(|error| Error::Format(error.to_string()))?;
    text.push('\n');
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, self_weight: f64, total_weight: f64, samples: u64) -> Row {
        Row {
            name: name.to_owned(),
            self_weight: Weight::new(self_weight),
            total_weight: Weight::new(total_weight),
            samples,
        }
    }

    fn rows() -> Vec<Row> {
        vec![
            row("malloc", 30.0, 90.0, 3),
            row("libc.so.6`memcpy", 10.0, 10.0, 1),
        ]
    }

    #[test]
    fn a_tsv_leads_with_the_name_and_names_the_unit() {
        let text = delimited_text(&rows(), '\t', true, Unit::Milliseconds);
        assert_eq!(
            text,
            "name\tself_ms\ttotal_ms\tsamples\n\
             malloc\t30\t90\t3\n\
             libc.so.6`memcpy\t10\t10\t1\n"
        );
    }

    #[test]
    fn a_pipeline_number_does_not_lose_its_decimals() {
        let text = delimited_text(
            &[row("tiny", 0.04, 0.0, 1)],
            '\t',
            false,
            Unit::Milliseconds,
        );
        assert_eq!(text, "tiny\t0.04\t0\t1\n");
    }

    #[test]
    fn a_csv_quotes_what_it_must() {
        let text = delimited_text(&rows(), ',', false, Unit::Milliseconds);
        assert_eq!(text, "malloc,30,90,3\nlibc.so.6`memcpy,10,10,1\n");
        let quoted = delimited_text(&[row("a,b", 0.0, 0.0, 0)], ',', false, Unit::Samples);
        assert_eq!(quoted, "\"a,b\",0,0,0\n");
        let quotes = delimited_text(&[row("a\"b", 0.0, 0.0, 0)], ',', false, Unit::Samples);
        assert_eq!(quotes, "\"a\"\"b\",0,0,0\n");
    }

    #[test]
    fn a_tab_inside_a_name_does_not_break_the_columns() {
        let text = delimited_text(&[row("a\tb\nc", 0.0, 0.0, 0)], '\t', false, Unit::Samples);
        assert_eq!(text, "a b c\t0\t0\t0\n");
    }

    #[test]
    fn a_table_aligns_and_counts_shares_of_the_run() {
        let text = table_text(&rows(), true, Unit::Milliseconds, Weight::new(100.0), false);
        assert_eq!(
            text,
            concat!(
                "self (ms)  self%  total (ms)  samples  name\n",
                "     30.0  30.0%        90.0        3  malloc\n",
                "     10.0  10.0%        10.0        1  libc.so.6`memcpy\n",
            )
        );
    }

    #[test]
    fn a_table_without_a_header_starts_at_the_first_row() {
        let text = table_text(&rows(), false, Unit::Samples, Weight::new(40.0), false);
        let first = text.lines().next().unwrap();
        assert!(first.trim_start().starts_with("30.0"), "{text}");
        assert!(first.contains("75.0%"), "{text}");
        assert_eq!(text.lines().count(), 2);
    }

    #[test]
    fn color_styles_the_table_without_moving_its_columns() {
        let plain = table_text(&rows(), true, Unit::Milliseconds, Weight::new(100.0), false);
        let colored = table_text(&rows(), true, Unit::Milliseconds, Weight::new(100.0), true);

        // The escapes are there: bold header, red for a 30% share is yellow...
        assert!(colored.contains("\x1b[1m"), "header bold");
        assert!(colored.contains("\x1b[33m"), "30% is in the yellow band");
        // ...and stripping them gives the plain table byte for byte.
        let stripped = strip_ansi(&colored);
        assert_eq!(stripped, plain);
    }

    #[test]
    fn a_placeholder_name_is_dim() {
        let text = table_text(
            &[row("0x1a2b", 0.0, 0.0, 1)],
            false,
            Unit::Samples,
            Weight::new(10.0),
            true,
        );
        assert!(text.contains("\x1b[2m0x1a2b\x1b[0m"), "{text:?}");
        assert!(!text.contains("\x1b[2mmain"), "a real name is not dim");
    }

    #[test]
    fn machine_formats_have_no_escapes() {
        // Only the table arm receives the color flag, so this is structural,
        // but it is the promise scripts rely on.
        for text in [
            delimited_text(&rows(), '\t', true, Unit::Milliseconds),
            delimited_text(&rows(), ',', true, Unit::Milliseconds),
            json_text(&rows(), Unit::Milliseconds, Weight::new(100.0)).unwrap(),
        ] {
            assert!(!text.contains('\x1b'), "{text}");
        }
    }

    /// Drop every `ESC [ ... m` sequence, for comparing styled to plain.
    fn strip_ansi(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find('\x1b') {
            out.push_str(&rest[..start]);
            let after = &rest[start..];
            match after.find('m') {
                Some(end) => rest = &after[end + 1..],
                None => return out,
            }
        }
        out.push_str(rest);
        out
    }

    #[test]
    fn json_carries_the_unit_once_and_shares_per_row() {
        let text = json_text(&rows(), Unit::Milliseconds, Weight::new(100.0)).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["unit"], "ms");
        assert_eq!(parsed["total"], 100.0);
        let first = &parsed["rows"][0];
        assert_eq!(first["name"], "malloc");
        assert_eq!(first["samples"], 3);
        assert_eq!(first["self"], 30.0);
        let share = first["self_share"].as_f64().unwrap();
        assert!((share - 0.3).abs() < 1e-9, "{share}");
    }

    fn node(name: &str, self_weight: f64, total_weight: f64, children: Vec<TreeNode>) -> TreeNode {
        TreeNode {
            name: name.to_owned(),
            self_weight: Weight::new(self_weight),
            total_weight: Weight::new(total_weight),
            children,
        }
    }

    fn tree() -> Tree {
        Tree {
            roots: vec![node(
                "main",
                0.0,
                10.0,
                vec![
                    node("work", 2.0, 6.0, vec![node("memcpy", 4.0, 4.0, vec![])]),
                    node("idle", 4.0, 4.0, vec![]),
                ],
            )],
        }
    }

    fn diff_rows() -> Vec<DiffRow> {
        vec![
            DiffRow {
                name: "malloc".to_owned(),
                base: Weight::new(10.0),
                new: Weight::new(30.0),
                delta: Weight::new(20.0),
                change: 0.2,
            },
            DiffRow {
                name: "memcpy".to_owned(),
                base: Weight::new(5.0),
                new: Weight::new(0.0),
                delta: Weight::new(-5.0),
                change: -0.05,
            },
        ]
    }

    #[test]
    fn a_tree_indents_children_under_their_caller() {
        let text = tree_table(&tree().roots, true, Unit::Milliseconds);
        assert_eq!(
            text,
            concat!(
                "total (ms)  self (ms)  name\n",
                "      10.0        0.0  main\n",
                "       6.0        2.0    work\n",
                "       4.0        4.0      memcpy\n",
                "       4.0        4.0    idle\n",
            )
        );
    }

    #[test]
    fn a_tree_pipeline_carries_the_depth_as_a_column() {
        let text = tree_delimited(&tree().roots, '\t', true, Unit::Milliseconds);
        assert_eq!(
            text,
            "name\tdepth\tself_ms\ttotal_ms\n\
             main\t0\t0\t10\n\
             work\t1\t2\t6\n\
             memcpy\t2\t4\t4\n\
             idle\t1\t4\t4\n"
        );
    }

    #[test]
    fn tree_json_nests_children() {
        let text = tree_json(&tree().roots, Unit::Milliseconds).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["unit"], "ms");
        assert_eq!(parsed["roots"][0]["name"], "main");
        assert_eq!(parsed["roots"][0]["children"][0]["name"], "work");
        assert_eq!(
            parsed["roots"][0]["children"][0]["children"][0]["name"],
            "memcpy"
        );
    }

    #[test]
    fn a_diff_shows_both_sides_and_the_signed_change() {
        let text = diff_table(&diff_rows(), true, Unit::Milliseconds);
        assert_eq!(
            text,
            concat!(
                "base (ms)  new (ms)  delta (ms)  change  name\n",
                "     10.0      30.0       +20.0  +20.0%  malloc\n",
                "      5.0       0.0        -5.0   -5.0%  memcpy\n",
            )
        );
    }

    #[test]
    fn a_diff_pipeline_keeps_change_a_fraction() {
        let text = diff_delimited(&diff_rows(), ',', false, Unit::Milliseconds);
        assert_eq!(text, "malloc,10,30,20,0.2\nmemcpy,5,0,-5,-0.05\n");
    }

    #[test]
    fn diff_json_carries_both_totals() {
        let text = diff_json(
            &diff_rows(),
            Unit::Milliseconds,
            Weight::new(100.0),
            Weight::new(120.0),
        )
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["base_total"], 100.0);
        assert_eq!(parsed["new_total"], 120.0);
        assert_eq!(parsed["rows"][0]["delta"], 20.0);
        assert_eq!(parsed["rows"][1]["change"], -0.05);
    }

    #[test]
    fn an_empty_result_keeps_the_envelope() {
        let text = json_text(&[], Unit::Milliseconds, Weight::ZERO).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["unit"], "ms");
        assert_eq!(parsed["rows"].as_array().unwrap().len(), 0);
        assert_eq!(
            delimited_text(&[], '\t', true, Unit::Milliseconds),
            "name\tself_ms\ttotal_ms\tsamples\n"
        );
    }
}
