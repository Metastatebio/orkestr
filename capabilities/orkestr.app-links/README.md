# Apps links overlay

The granted `install` operation asks Core to publish the catalog configured
by `ORKESTR_V2_APP_LINKS_SOURCE`. Core validates the source and records the
catalog and invocation receipt in one transaction. Repeating an invocation
returns its receipt. A new invocation with identical bytes leaves the
publication in place. The owner sees the catalog on the next Apps page
request.

The runner uses the peer-attested private socket and has no catalog mounts.
The standalone installer with explicit fixture paths remains available for
testing the file format and the legacy cutover. Activation requires a paired
Host release that stages the source and can hand the catalog back to the
legacy installer.
