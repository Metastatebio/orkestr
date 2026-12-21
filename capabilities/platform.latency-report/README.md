# platform.latency-report

Reports 24 hours of coordinator answer timestamps and historical Core sequence anchors, grouped by conversation. Answer times prefer recorded delivery time and fall back to creation time. Transport latency requires verified intake and delivery evidence.

The watcher checks the same exact-file transport evidence as
`platform.delivery-slo`. It reports verified external receipt coverage
alongside the Core observations. Producing the daily report requires Core
attribution and admission to the scheduled owner-report route.

The runner supplies the same Store reader and exact read-only mounts as
[Delivery SLO](../platform.delivery-slo/README.md). Both use the same receipt
replay suite.

Core access requires the attested local socket and invocation read credential. The package is proposed and defaults to deny.

[Host parity and required interfaces](../source-maps/w1-11e.md)

The scheduled entry point joins the same scoped Core and external receipt
evidence as Delivery SLO. It writes the report under `/state` and sends the
scheduled-report notice to the enrolled owner ingress. The full report
remains available in capability state.

The watcher publishes once per Berlin date. After a published notice it
atomically writes `/state/state.json` with format
`orkestr-latency-report-state-v1`, `last_report_date` (Berlin) and
`last_report_at`. A scheduled run whose Berlin date is already recorded exits
without a notice. A missing or unreadable record publishes once. The Host cut
seeds this record from the newest legacy report.
