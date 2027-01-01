# Set up with Docker

You need Docker with Compose, on Linux (x86_64 or ARM) or on a Mac with Apple
Silicon. The first build takes 20 to 30 minutes on a small machine and needs
about 10 GB of free disk. You also need a ChatGPT account: Orkestr runs Codex
with your own sign-in. Claude is optional.

## Start

```sh
git clone https://github.com/Metastatebio/orkestr.git
cd orkestr
printf 'ORKESTR_SOURCE_COMMIT=%s\n' "$(git rev-parse HEAD)" > packaging/oss/.env
docker compose -f packaging/oss/compose.yaml up -d --build
```

Docker builds exactly that public commit. Changes in your checkout are not part of it.
To build faster, add `ORKESTR_BUILD_JOBS=4` (or your number of cores) to the `.env` file.

Open **http://127.0.0.1:19822**. Use this address, not `localhost`.

1. **Create your account**: a username and a password of at least 12 characters.
2. **Connect models**: sign in to Codex on OpenAI's own page with the code shown.
   If you also want Claude, sign in to it first ([below](#claude-optional)); it cannot be
   added after the next step yet.
3. **Activate models**: type your Orkestr password once more. After about a minute
   the page opens your first chat.

After a restart, the page asks you to sign in. Nobody can create a second owner.

## Claude (optional)

Sign in with Anthropic's own program, in a terminal:

```sh
docker compose -f packaging/oss/compose.yaml exec orkestr orkestr-beta login claude
```

Without Compose: `docker exec -it orkestr orkestr-beta login claude`.

The first time, this downloads Claude Code from Anthropic (about 110 MB); it is not
part of Orkestr. [Anthropic's terms](https://code.claude.com/docs/en/legal-and-compliance)
apply to it. For a Console account (pay per use), add `--console`. Orkestr does not see
what you type there, and its web pages never ask for a Claude code.

## Everyday commands

```sh
docker compose -f packaging/oss/compose.yaml logs
docker compose -f packaging/oss/compose.yaml down    # stops it, keeps your data
docker compose -f packaging/oss/compose.yaml up -d
```

Your chats and sign-ins are in two Docker volumes, `state` and `credentials`.
`down -v` deletes them for good. Before you change the version, [back them up](upgrade.md).

## Who can create the account

Compose publishes the port on `127.0.0.1` only and sets `ORKESTR_OSS_LOCAL_SETUP=1`.
This setting trusts the first person who reaches that port, so never use it on a
public or shared address. An SSH tunnel to the port is fine.

Without the setting, Orkestr prints a first-time setup token to its log. Choose
**First-time setup** and paste it. To use another port or your own domain, see
[Open it at another address](public-address.md).

## Without Compose

With an image you have built:

```sh
docker run -d --name orkestr --cap-add SYS_PTRACE \
  -e ORKESTR_OSS_LOCAL_SETUP=1 -p 127.0.0.1:19822:19823 \
  -v orkestr-state:/state -v orkestr-credentials:/credentials \
  orkestr-v2-beta:local
```

`SYS_PTRACE` lets the small root manager check which server program it started.
The agents run as an ordinary user without any special rights.

The image has the licences of Orkestr's Rust and browser packages and of Codex in
`/opt/orkestr/licenses`, and those of its Debian packages in `/usr/share/doc`.
