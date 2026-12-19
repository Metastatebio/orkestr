# Core WhatsApp route switch

One physical WhatsApp account serves every bound chat. That account belongs either to
Legacy (the Python adapter and the V1 sender) or to Core (the
[Web leaf](../../transports/whatsapp-web/README.md) behind the Core listener), never
both. A switch moves every binding of the account in one step, and a reversal
moves them all back.

## Selector

`ORKESTR_V2_WHATSAPP_ROUTE` names a private JSON file that Core reads once at
startup. Without the variable, Core changes nothing.

```json
{"format":"orkestr-whatsapp-route-v1","mode":"legacy",
 "manifest":"/abs/route-manifest.json",
 "listener":{"socket":"/abs/leaf.sock","certificate_chain":"/abs/core.pem",
   "private_key":"/abs/core.key","client_ca":"/abs/leaf-ca.pem"}}
```

The manifest lists every enabled binding of the account, with its chat, chat
kind, Core conversation, pending limit, attachment grant and reviewed sender
aliases. Each binding names exactly one owner participant. The manifest's
`peer_id` is the lowercase SHA-256 of the leaf client certificate's DER. The
manifest is private host data, and the
[route switch Store module](../../crates/store-sqlite/src/whatsapp/switch.rs)
defines its schema.

At startup Core works in this order:

1. Enroll the manifest in one transaction. A replay of the same rows changes
   nothing. A row that differs from the enrolled one refuses the whole manifest.
   A new account starts with Legacy as owner and its transport account disabled.
2. Retire a sender peer persisted by the previous process.
3. For `core`, bind the listener first. Then move the owner from Legacy to Core
   with a compare-and-swap. Drain inputs that were held while Legacy owned the
   account.
4. For `legacy`, move the owner from Core to Legacy. No listener is bound.

Core logs `whatsapp_route owner=… bindings=… created=… unchanged=… drained=…
manifest=… listener=on|off`. A refusal logs `ALERT whatsapp_route_refused
reason=<code>`, leaves the owner unchanged and never stops the server. The codes
are `config_invalid`, `manifest_invalid`, `manifest_conflict`, `listener_failed`,
`legacy_in_flight`, `bindings_incomplete`, `peer_connected`,
`attempts_in_flight`, `concurrent_switch`, `disabled` and `store_unavailable`.

## Fences

- **Legacy owner.** The transport account is disabled, so a leaf cannot start a
  session. It can neither observe nor send. Core egress refuses every send, and
  the Legacy automatic-reply reservation path stays open.
- **Core owner.** The transport account is enabled under a fresh epoch. Legacy
  automatic-reply reservations are fenced for the account.
- **Per input.** Each input keeps the path that reserved its reply first.
  Core refuses an input that Legacy reserved, and Legacy refuses an input that
  Core queued. A queued Core send stays queued while Legacy owns the account. It
  leaves exactly once after the next switch to Core.
- **Switch to Core** waits while Legacy holds a reservation whose bytes may still
  be written. It also requires every enabled binding to have an owner alias and a
  matching egress binding.
- **Switch to Legacy** waits for a connected sender peer to retire. On
  retirement, in-flight attempts become unknown and are never re-sent. A
  reservation that was not completed stays in Core custody, and the report
  counts it under `ingress.reserved`. The leaf replays it under its original
  event identity after the next switch to Core.
- Concurrent switch attempts serialize on the Store writer. Exactly one
  performs a move. The others return `Unchanged` or `Conflict`.
- A provider ACK can carry the leaf's durable correlation, made up of the binding,
  send and attempt IDs. That correlation binds the provider ID to the exact
  attempt whose result Core lost, so the send settles under a later epoch. A
  second, different provider ID for the same attempt holds the send as
  contradictory evidence.

## Listener

The listener is a Unix socket with mode 0660 that accepts TLS 1.3 only. It
requires a client certificate from the configured client CA. The private key
must be readable only by its owner. A stale socket is replaced, and any other
file at that path refuses the bind. At most four leaf connections are served at
once. Each connection runs the
[ingress peer](whatsapp-ingress.md) under the certificate's fingerprint.
Outbound dispatch and the reply producers are not composed with this listener
yet. Until they are, Core receives over this path but sends nothing.

## Rehearsal

The Store rehearsal uses a synthetic Store with 76 bindings and covers:

- atomic enrollment, including the shadow-leaf fence;
- one writer among concurrent switches;
- inbound replay across restart, cut and reversal without loss or duplicate;
- the Legacy reservation hold;
- outbound exactly once across a reconnect, a reversal and a repeated cut.

The listener rehearsal runs the cut, the reversal and a repeated cut over a real
mutual-TLS socket. Text and a staged document replay with identical receipts.

```sh
cargo test -p orkestr-v2-store-sqlite --lib whatsapp::switch
cargo test -p orkestr-v2-server --lib whatsapp::listener whatsapp::route
```

The listener tests need `openssl` for their short-lived synthetic PKI.
