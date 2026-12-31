# Vault: stored logins

The owner manages these items on the Credentials page ([credentials](credentials.md)),
which can also use OpenBao as the store instead of this vault.

Rules that hold throughout: a secret value never reaches a chat, a thread
message, a log, a Git commit, or a browser other than the owner's own view of
an item. Errors and audit records carry fixed codes and ids, never values.

## Data model

The vault has four tables.

| Table | Holds |
| --- | --- |
| `vault_items` | One login per row. Plain metadata: `id` (`vi_` + 32 hex; imported items keep their V1 id), `owner_id`, `name`, `url`, normalised `domain`, `tags`, `has_password`, `has_totp`, `single_use`, `revision`, creation, update, login-update and last-use times. Secret part: `sealed` (age ciphertext), `sealed_sha256`, and `recipients` (fingerprints the ciphertext was sealed to). |
| `vault_thread_grants` | Which chat may use an item: `(item_id, v1_thread_id, granted_at)`. Deleted with the item. |
| `vault_import_sources` | One row per imported V1 item: `(source, source_id) -> item_id`, the source checksum and the item revision the import wrote. This is what makes the import idempotent. |
| `vault_audit` | Value-free events: `item_created`, `item_updated`, `login_replaced`, `item_deleted`, `grants_changed`, `import_applied`, `owner_reveal`, `stored_login_read`, `stored_login_check`, `stored_login_refused`, with item, chat, desk, site, operation and a short code. |

The sealed part is one unit: `ORKESTR-VAULT-LOGIN/1\n` followed by JSON
`{version, owner_id, item_id, url, domain, username, password, notes, fields,
totp}`. URL and domain are sealed together with the password on purpose (see
below), so changing the URL means replacing the login. Name and tags are plain
metadata and can be edited alone.

## Encryption at rest

The vault reuses the attachment model ([attachment encryption](attachment-encryption.md)): age
(X25519) ciphertext, and **the server holds no identity that opens it**.

Each login is sealed, inside its write transaction, to:

1. **The stored-login reader recipient.** Its private identity is generated
   and kept by root on the host, in a root-only file next to the helper. The
   server only knows the public `age1...` recipient and the SHA-256 of the
   reader's access token.
2. **The owner's active browser recipients**: the same keys the web UI already
   enrols for attachments (`/api/v2/attachment-keys`). The browser keeps its
   identity in local storage, so the owner can view a login in a browser that
   was enrolled when it was sealed.

What the server can and cannot do:

| | Server |
| --- | --- |
| Read stored passwords from the database, a backup or a stolen disk | No: only ciphertext and public recipients are stored |
| See a password the owner types in the web UI or an import sends | Yes, in memory for the duration of that request, then only ciphertext is written |
| Send a login to a site of its choosing through the helper | No: the helper decrypts and uses the **sealed** URL and domain, checks the item id inside the ciphertext, and only types on an HTTPS page of that domain |
| Hand ciphertext to the helper or the owner's browser | Yes, that is how both read it |

So the helper, which must type passwords, decrypts on the host as root; the
web server does not. Root on the host can read everything, as before.

Consequences, stated so nobody is surprised:

- A browser enrolled after a login was sealed cannot show it. Replace the
  login (or re-run the import) to include the new browser.
- Rotating the reader identity needs a re-seal: root decrypts with the old
  identity and re-imports.
- If no reader is configured when a login is written, it is sealed for the
  owner's browsers only and the stored-login read refuses it
  (`credential_not_sealed_for_reader`) until the login is replaced. If there
  is neither a reader nor an enrolled browser, the write is refused
  (`vault_recipient_required`).

## Owner routes (web UI)

All owner routes accept **only a password-signed-in browser session** (session
kind `browser`). Machine Bearer sessions and service-credential sessions (the
adapter's) are refused with 401. Every mutation goes through the router's
Origin, Host and `x-orkestr-csrf` guard. While the Credentials page uses another
store ([credentials](credentials.md)), every change below answers `409 vault_read_only`; reads
still work.

| Method | Path | Notes |
| --- | --- | --- |
| GET | `/api/v2/vault` | Status: item count, reader configured and its fingerprint, active browser recipients, whether a write can be sealed |
| GET | `/api/v2/vault/items` | Metadata, grants and recipients; never ciphertext or values |
| POST | `/api/v2/vault/items` | `{name, url, username, password, notes, tags}`; sealed before storage |
| PATCH | `/api/v2/vault/items/{id}` | `{expected_revision, name?, tags?}` |
| PUT | `/api/v2/vault/items/{id}/login` | `{expected_revision, url, username, password, notes}`: replaces the sealed login |
| PUT | `/api/v2/vault/items/{id}/grants` | `{expected_revision, v1_thread_ids}` |
| DELETE | `/api/v2/vault/items/{id}` | |
| GET | `/api/v2/vault/items/{id}/sealed` | Ciphertext for the owner's browser to decrypt; audited as `owner_reveal` |
| POST | `/api/v2/vault/import` | Items of another vault; body up to 2 MiB, 500 items |
| GET | `/api/v2/vault/audit` | Newest value-free events |

The Settings page has a Vault section: list, add, edit name and tags, replace
a login, delete, show a login (decrypted in the browser), thread grants, the
import and the audit list. Responses use `Cache-Control: no-store`.

## Stored-login read API (helper)

`POST /api/v2/vault/stored-login`, called by the root helper while it holds the
desk lease:

```json
{"conversation_id": "<uuid>", "desk": "<slug>", "fencing_token": "<lease token>",
 "site": "app.example.com", "mode": "auto", "operation": "<broker op id>", "check": false}
```

- Authentication: header `x-orkestr-vault-reader` with the reader token; no
  Cookie, Authorization or Origin. The server compares SHA-256 digests.
- The conversation must hold the active lease of that desk with that fencing
  token (the same fence the desk lease routes use). The thread identity of the lease
  comes from the server's lease record, not from the request.
- `mode: "auto"` is the automatic stored-login policy of the helper: exactly one
  password login that is not single-use and whose domain equals the site or is
  a parent of it (never a sibling or a subdomain of the site), sealed for the
  current reader. None gives `404 no_credential_for_site`, more than one
  `409 credential_ambiguous`.
- `mode: "configured"` keeps the helper's per-chat allow-list: `item_ids` (at
  most 16) are the only candidates, the item must be granted to the lease's
  V1 thread, and the domain may match in either direction, as in V1.
- `check: true` returns metadata only (the helper's read-only `--check`).
- The response is `{item_id, url, domain, login_updated_at_ms, sealed_base64}`.
  Every answer, including refusals once the reader is authenticated, writes one
  audit event. Reads are rate limited (60 per minute).

The helper keeps its own policy (owner desks, proven chat, audit-before-use),
its root ledger of chat-and-desk grants and its audit log. V2 adds the server
side of the same decision, so neither side alone can widen it.

## Grants and audit

- **Thread grants** (V1 `threadGrants`) are imported as data and editable by
  the owner. They only matter to `configured` mode. No agent route
  returns a value to a thread.
- **Automatic stored-login grants** stay where they are: the helper's root
  ledger and audit log.
- **Audit**: `vault_audit` as above. The owner sees it in the UI. It holds no
  values; the tests scan responses, audit rows and the database file for a
  synthetic password.
