# Static demo access

This optional helper gives a dedicated static demo a password form and
an invitation URL. It has no dependency on the Orkestr server or account
sessions and is installed separately by the operator. Run it behind HTTPS
on a hostname reserved for a single demo.

Provision with Python 3.9 or later and supply two new paths in protected
directories. For example, for a synthetic hostname:

```sh
python3 -B provision.py --origin https://demo.example.invalid --title 'Demo' \
  --expires "$(date --iso-8601=seconds -d '+14 days')" --config /private/demo/config.json \
  --handoff /private/demo/handoff.json
```

Choose a future expiry within 90 days. The configuration contains a
password verifier, invite digest and session key. The handoff file
contains the password and invitation URL. Limit access to the intended
recipient and keep it out of logs, chat, source control and backups
with broader access.

Run `gate.py --config /private/demo/config.json --socket /run/demo/access.sock`
with an isolated service identity and a group shared only with the
reverse proxy. The service listens on the Unix socket only.

On the dedicated HTTPS host, proxy the exact endpoints
`/__demo/access/`, `/__demo/access/invite.js`, `/__demo/access/password`
and `/__demo/access/invite` to the gate. Preserve the configured Host
header. Overwrite `X-Demo-Client-IP` using the connection address from
a trusted proxy. Do not pass incoming values of that header. The
reverse proxy should use `GET /__demo/check` privately before granting
access to an allowlist of static files. Exclude the check endpoint from
public routes. Never serve files outside the demo directory.

The invitation travels in the URL fragment and is exchanged through
a same-origin POST. Disable access logs and any body logging for the
dedicated host and set `Referrer-Policy: no-referrer`,
`Cache-Control: private, no-store` and `X-Robots-Tag: noindex, nofollow`
on all routes. The eight-hour session is valid only on the dedicated
hostname. Rotating the session key revokes existing sessions. Do not
reuse this invitation for access to private documents or other sites.

Run `python3 -B test_gate.py` from this directory. The tests use an
isolated temporary socket and synthetic credentials.
