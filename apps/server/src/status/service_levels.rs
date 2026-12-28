//! The last reading of the service levels, for the metrics listener and the app.
use orkestr_v2_contracts::task_center::ServiceLevels;
use orkestr_v2_store_sqlite::Store;
use std::fmt::Write;
use std::sync::{Mutex, PoisonError};

static LAST: Mutex<Option<ServiceLevels>> = Mutex::new(None);

/// Measure now. After a failed reading the levels are unknown, never 0.
pub(crate) async fn measure(store: &Store) {
    let read = store.check_service_levels().await.unwrap_or_else(|error| {
        eprintln!("orkestr-v2-server service_levels read_failed error={error:?}");
        None
    });
    *LAST.lock().unwrap_or_else(PoisonError::into_inner) = read;
}

pub(crate) fn last() -> Option<ServiceLevels> {
    LAST.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

pub(crate) fn prometheus(out: &mut String) {
    write(last().as_ref(), out);
}

fn write(read: Option<&ServiceLevels>, out: &mut String) {
    let _ = writeln!(
        out,
        "# HELP orkestr_v2_service_levels_known Whether the last reading of the service levels worked.\n# TYPE orkestr_v2_service_levels_known gauge\norkestr_v2_service_levels_known {}",
        u8::from(read.is_some())
    );
    let Some(read) = read else { return };
    out.push_str("# HELP orkestr_v2_service_level Measured value over 28 days.\n# TYPE orkestr_v2_service_level gauge\n");
    for level in &read.levels {
        if let Some(value) = level.value {
            let _ = writeln!(
                out,
                "orkestr_v2_service_level{{name=\"{}\"}} {value}",
                level.name
            );
        }
    }
    out.push_str("# HELP orkestr_v2_service_count Counted over 28 days, by outcome.\n# TYPE orkestr_v2_service_count gauge\n");
    for count in &read.counts {
        let _ = writeln!(
            out,
            "orkestr_v2_service_count{{what=\"{}\",outcome=\"{}\"}} {}",
            count.what, count.outcome, count.value
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orkestr_v2_contracts::task_center::{ServiceCount, ServiceLevel};

    #[test]
    fn an_unread_level_is_unknown_and_an_unused_one_has_no_value() {
        let mut out = String::new();
        write(None, &mut out);
        assert!(out.contains("orkestr_v2_service_levels_known 0"));
        assert!(!out.contains("orkestr_v2_service_level{"));
        let level = |name: &str, value| ServiceLevel {
            name: name.into(),
            title: String::new(),
            value,
            limit: 99.0,
            percent: true,
        };
        let mut out = String::new();
        write(
            Some(&ServiceLevels {
                read_ms: 1,
                levels: vec![level("used", Some(97.5)), level("unused", None)],
                counts: vec![ServiceCount {
                    what: "events".into(),
                    outcome: "admitted".into(),
                    value: 3,
                }],
            }),
            &mut out,
        );
        assert!(out.contains("orkestr_v2_service_levels_known 1"));
        assert!(out.contains("orkestr_v2_service_level{name=\"used\"} 97.5"));
        assert!(!out.contains("unused"));
        assert!(out.contains("orkestr_v2_service_count{what=\"events\",outcome=\"admitted\"} 3"));
    }
}
