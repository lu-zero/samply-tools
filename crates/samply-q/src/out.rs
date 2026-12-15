//! Writing rows: aligned columns for a terminal, delimited for a pipeline,
//! JSON for a program.
//!
//! A table puts the name last, where the eye lands; a delimited format puts it
//! first, where `cut -f1` lands.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;

use samply_profile::{DiffRow, Error, Profile, Row, Tree, Unit, Weight};

use crate::cli::{Global, OutputFormat};

/// Where a query's output goes.
pub struct Out {
    sink: Box<dyn Write>,
    format: OutputFormat,
    header: bool,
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
        })
    }

    /// The rows of a query on `profile`.
    pub fn rows(&mut self, rows: &[Row], profile: &Profile) -> Result<(), Error> {
        let (unit, total) = (profile.unit(), profile.total_weight());
        let text = match self.format {
            OutputFormat::Table => table_text(rows, self.header, unit, total),
            OutputFormat::Tsv => delimited_text(rows, '\t', self.header, unit),
            OutputFormat::Csv => delimited_text(rows, ',', self.header, unit),
            OutputFormat::Json => json_text(rows, unit, total)?,
        };
        self.write(text.as_bytes())
    }

    /// A call tree.
    pub fn tree(&mut self, _tree: &Tree) -> Result<(), Error> {
        // TODO: indent by depth, keep the numeric columns aligned with the
        // rows of a `stat`, and let a caller's weight order the children.
        Err(Error::Unimplemented("writing a call tree"))
    }

    /// The rows of a comparison.
    ///
    /// Both profiles are passed because the two sides have their own totals:
    /// a baseline share divided by the new profile's total would be wrong
    /// whenever the two recordings lasted differently.
    pub fn diff(
        &mut self,
        _rows: &[DiffRow],
        _base: &Profile,
        _new: &Profile,
    ) -> Result<(), Error> {
        // TODO: the same columns plus a signed delta and its share, ordered by
        // whichever the caller asked for.
        Err(Error::Unimplemented("writing a diff"))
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
fn table_text(rows: &[Row], header: bool, unit: Unit, total: Weight) -> String {
    let mut lines: Vec<[String; 5]> = Vec::with_capacity(rows.len() + 1);
    lines.push([
        format!("self ({unit})"),
        "self%".to_owned(),
        format!("total ({unit})"),
        "samples".to_owned(),
        "name".to_owned(),
    ]);
    for row in rows {
        lines.push([
            format!("{:.1}", row.self_weight.get()),
            format!("{:.1}%", row.self_share(total) * 100.0),
            format!("{:.1}", row.total_weight.get()),
            row.samples.to_string(),
            row.name.clone(),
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
        let text = table_text(&rows(), true, Unit::Milliseconds, Weight::new(100.0));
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
        let text = table_text(&rows(), false, Unit::Samples, Weight::new(40.0));
        let first = text.lines().next().unwrap();
        assert!(first.trim_start().starts_with("30.0"), "{text}");
        assert!(first.contains("75.0%"), "{text}");
        assert_eq!(text.lines().count(), 2);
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
