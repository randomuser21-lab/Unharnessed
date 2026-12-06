//! The sink's unit battery: the filter precedence, the level hint, and the
//! ISO stamp.

use crate::filter::Filter;
use crate::timestamp::format_iso;
use tracing::level_filters::LevelFilter;

#[test]
fn filter_defaults_to_info_and_honours_off() {
    assert_eq!(Filter::parse("").default, LevelFilter::INFO);
    assert_eq!(Filter::parse("trace").default, LevelFilter::TRACE);
    assert!(Filter::parse("off").is_off());
    assert!(!Filter::parse("bogus").is_off());
}

#[test]
fn filter_longest_target_prefix_wins() {
    let filter = Filter::parse("info,uh_core::mcp=debug");
    assert!(filter.level_enabled(tracing::Level::DEBUG, "uh_core::mcp"));
    assert!(filter.level_enabled(tracing::Level::DEBUG, "uh_core::mcp::manager"));
    assert!(!filter.level_enabled(tracing::Level::DEBUG, "uh_core::session"));
    assert!(filter.level_enabled(tracing::Level::INFO, "uh_core::session"));
}

#[test]
fn max_level_ignores_off_directives() {
    assert_eq!(
        Filter::parse("info,uh_core=off").max_level(),
        LevelFilter::INFO
    );
    assert_eq!(
        Filter::parse("info,uh_core=debug").max_level(),
        LevelFilter::DEBUG
    );
    assert_eq!(
        Filter::parse("off,uh_core=debug").max_level(),
        LevelFilter::DEBUG
    );
}

#[test]
fn iso_stamp_is_utc_epoch() {
    assert_eq!(format_iso(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(format_iso(1_700_000_000_123), "2023-11-14T22:13:20.123Z");
}
