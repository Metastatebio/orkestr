# Operator alert class report

The proposed `bin/report` tool reads operator posts through Core using the
systemd `core-read` credential. Host supplies `ORKESTR_CORE_READ_SOCKET`
and `ORKESTR_CORE_READ_UID` for the attested local listener, plus
`ORKESTR_OPERATOR_CONVERSATION` and `ORKESTR_ALERT_CLASSES`. The bound chat
must match the operator conversation. The output contains aggregate
immediate and digest counts. Digest classification rules remain on Host.
