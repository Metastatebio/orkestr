# platform.deadline-continuation

The granted watcher asks Core to baseline older deadline cuts and to continue
new cuts in chats covered by the capability's grant. Core owns the input,
window queue and per-run receipt. It refuses to generate a continuation when
the retained result evidence is incomplete.

The offline observation entry point reports the cuts, input acceptance times,
result dispositions and current window targets. Both paths use the
peer-attested socket and dispatch credential. The package defaults to deny.

[Host parity and required interfaces](../source-maps/w1-11e.md)
