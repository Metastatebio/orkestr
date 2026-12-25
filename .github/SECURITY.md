# Security

## Report a problem

Do not put exploit details, secrets or real account data in a public issue. Open a
[security contact request](https://github.com/Metastatebio/orkestr/issues/new?template=security_contact.md)
without details, and we will arrange a private channel.

## Run it safely

Orkestr is beta software for a single owner. Its agents can run commands, edit files
and control browsers.

- The Compose setup listens on `127.0.0.1` only. Keep it that way. For remote access,
  use a private network or an SSH tunnel.
- The Docker volumes hold your chats and provider logins. Protect them and their backups.
- Never commit keys, tokens, WhatsApp sessions, browser profiles, real chat IDs or
  private hostnames.
