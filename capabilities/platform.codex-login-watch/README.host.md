# Shared V2 Codex login watch

On 2026-12-09, ChatGPT revoked the shared refresh token. New V2 Codex Deep windows failed for about 90 minutes without an alert.

The root timer checks every five minutes. The watch reads the expiry of the access token in
`/home/orkestr/.codex/auth.json`. A missing, unreadable JWT payload or expired token triggers an alert.
Expiry under 30 minutes with a refresh more than 30 minutes old is a warning reason that also triggers the alert.
The watch reads `orkestr-codex-app-server` revocations after its saved journal cursor, starting with the last ten minutes.
A revocation remains active until the auth file is rewritten. It also checks for more than two setup failures in the last
ten minutes from `start-service` in `orkestr-v2-pilot.service`. Each counted failure follows an account readiness result
other than `ready` or `ok` from the same PID and boot within five seconds.

The watch stores its cursor and alert status in root-only `/var/lib/orkestr-codex-login-watch/state.json` (0600).
It sends one critical alert per outage and one recovery notice after the checks clear. Evidence contains reason codes,
expiry in hours and, for setup failures, the failure and distinct conversation counts. The watch submits alerts to
`orkestr-notify` in a separate transient unit so the watch service only needs write access to its state directory.
The notifier uses its normal immediate and recovery routes.

Install as root from this directory in a checkout pinned to a GitHub commit.

```sh
install -m 0755 orkestr-codex-login-watch /usr/local/sbin/orkestr-codex-login-watch
install -m 0644 systemd/orkestr-codex-login-watch.service systemd/orkestr-codex-login-watch.timer /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now orkestr-codex-login-watch.timer
```

Preview the checks and any pending notification as root with
`PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B ./orkestr-codex-login-watch --dry-run`.
Use `--status` for one line of status and reasons. Both modes leave the cursor and alert state untouched.
Run the network-free tests from this directory with
`PYTHONDONTWRITEBYTECODE=1 python3 -I -B test_codex_login_watch.py`.
