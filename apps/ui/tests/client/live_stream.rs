use orkestr_v2_ui::live_stream::{backoff_ms, Connection};

#[test]
fn backoff_doubles_to_a_ceiling() {
    let delays: Vec<u32> = (0..8).map(backoff_ms).collect();
    assert_eq!(delays, [0, 1000, 2000, 4000, 8000, 15000, 15000, 15000]);
    assert_eq!(backoff_ms(u32::MAX), 15000);
}

#[test]
fn connection_bar_shows_only_while_reconnecting() {
    let live = Connection::Live;
    assert_eq!(live.bar(), None);
    assert_eq!(Connection::default().bar(), None);
    let once = live.failed();
    assert_eq!(once, Connection::Reconnecting { failures: 1 });
    assert_eq!(once.bar(), Some("Reconnecting…"));
    assert_eq!(once.failed().failures(), 2);
    assert_eq!(Connection::Live.failures(), 0);
}
