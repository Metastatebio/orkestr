# orkestr.local-files

Reports the Host grant plan with `--conversation ID --dry-run` and optional `--kind`, `--rotate`, or `--revoke`. The runner must supply `ORKESTR_INVOCATION_CONVERSATION` and project the matching chat's grant, when present, as `local-files-grant` or `agent-timer-grant` in the private credential directory.

Core access requires the attested local socket and invocation read credential. The package is proposed and defaults to deny.

[Host parity and required interfaces](../source-maps/w1-11e.md)
