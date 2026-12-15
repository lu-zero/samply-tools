//! `samply-q` as a script sees it: the binary, its output and its exit codes.
//!
//! These drive the real command line over the engine's fixture, so the two
//! front ends cannot drift from the engine without a test going red.

use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;

/// The fixture both encodings share, committed with the engine.
fn fixture(name: &str) -> PathBuf {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.pop();
    path.push("samply-profile/tests/fixtures");
    path.push(name);
    path
}

fn samply_q(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_samply-q"))
        .args(args)
        .output()
        .expect("running samply-q")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("utf-8 output")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("utf-8 error output")
}

#[test]
fn a_json_profile_and_its_jslb_encoding_print_the_same_rows() {
    let json = fixture("out.json");
    let jslb = fixture("out.jslb");
    let json_out = samply_q(&["top", "--sort", "self", json.to_str().unwrap()]);
    let jslb_out = samply_q(&["top", "--sort", "self", jslb.to_str().unwrap()]);

    assert!(json_out.status.success(), "{}", stderr(&json_out));
    assert!(jslb_out.status.success(), "{}", stderr(&jslb_out));
    assert_eq!(stdout(&json_out), stdout(&jslb_out));
}

#[test]
fn json_names_the_unit_and_shares_divide_by_the_run() {
    let profile = fixture("out.jslb");
    let output = samply_q(&["stat", "-f", "json", profile.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));

    let document: Value = serde_json::from_str(&stdout(&output)).expect("JSON output");
    assert_eq!(document["unit"], "ms");
    let total = document["total"].as_f64().unwrap();
    let rows = document["rows"].as_array().unwrap();
    assert!(!rows.is_empty());

    let self_sum: f64 = rows.iter().map(|row| row["self"].as_f64().unwrap()).sum();
    assert!((self_sum - total).abs() < 1e-9, "{self_sum} vs {total}");

    for row in rows {
        let share = row["self_share"].as_f64().unwrap();
        assert!((0.0..=1.0).contains(&share), "{share}");
        assert_eq!(row["unit"], Value::Null, "the unit lives in the envelope");
    }
}

#[test]
fn the_table_puts_the_name_last() {
    let profile = fixture("out.json");
    let output = samply_q(&["top", profile.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let header = stdout(&output).lines().next().unwrap().to_owned();
    assert!(header.trim_end().ends_with("name"), "{header}");
}

#[test]
fn an_unreadable_profile_is_exit_two_and_names_the_file() {
    let missing = fixture("no-such-profile.json");
    let output = samply_q(&["top", missing.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("no-such-profile.json"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_bad_filter_is_exit_two_and_quotes_the_text() {
    let profile = fixture("out.jslb");
    let output = samply_q(&["top", "--match", "name =~", profile.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(2));
    let error = stderr(&output);
    assert!(error.contains("name =~"), "{error}");
}

#[test]
fn a_tree_indents_children_under_their_caller() {
    let profile = fixture("out.jslb");
    let output = samply_q(&[
        "tree",
        "--match",
        "name == \"main\"",
        "--depth",
        "1",
        profile.to_str().unwrap(),
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "header, main, idle, work: {lines:?}");
    assert!(lines[1].ends_with("main"), "{}", lines[1]);
    assert!(lines[2].contains("    idle"), "{}", lines[2]);
    assert!(lines[3].contains("    work"), "{}", lines[3]);
}
