//! The small fixture, read from disk in both encodings.
//!
//! Hermetic: only the two files committed beside this test are opened.

use samply_profile::query;
use samply_profile::{GroupBy, Query, Source, Symbols};

fn open(name: &str) -> Source {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    Source::open(path).unwrap()
}

#[test]
fn the_small_fixture_agrees_across_encodings() {
    let json = open("out.json");
    let jslb = open("out.jslb");

    assert_eq!(json.profile().unit(), jslb.profile().unit());
    assert_eq!(json.profile().interval(), jslb.profile().interval());
    assert_eq!(json.profile().total_weight(), jslb.profile().total_weight());
    assert_eq!(json.profile().sample_count(), jslb.profile().sample_count());
    assert_eq!(json.profile().thread_count(), jslb.profile().thread_count());

    // 8 samples of weight 1 at a 1 ms interval.
    assert_eq!(json.profile().sample_count(), 8);
    assert_eq!(json.profile().thread_count(), 1);
    assert_eq!(json.profile().total_weight().get(), 8.0);

    let symbols = Symbols::default();
    let query = Query::default();
    assert_eq!(
        query::rows(json.profile(), &symbols, &query).unwrap(),
        query::rows(jslb.profile(), &symbols, &query).unwrap()
    );

    let query = Query {
        group_by: GroupBy::Category,
        ..Query::default()
    };
    assert_eq!(
        query::rows(json.profile(), &symbols, &query).unwrap(),
        query::rows(jslb.profile(), &symbols, &query).unwrap()
    );
}
