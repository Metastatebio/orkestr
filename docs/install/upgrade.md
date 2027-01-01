# Back up and upgrade

Your chats and sign-ins are in two Docker volumes. A new version takes over the same
volumes and updates the database at its first start. An older version cannot open an
updated database, so make a backup first.

Use one terminal for all steps. Tell it the names of your volumes and your old version:

```sh
STATE=orkestr-state CREDENTIALS=orkestr-credentials
OLD=ghcr.io/otcan/orkestr:v2.0.0-beta.6
```

If you used Compose, the volumes have other names:
`STATE=orkestr-v2-beta_state CREDENTIALS=orkestr-v2-beta_credentials`.
`docker volume ls` shows them.

## 1. Stop it

```sh
docker stop -t 45 orkestr
```

With Compose, in the folder you started it from:
`docker compose -f v2/packaging/oss/compose.yaml down`. Never add `-v`, that deletes your data.

## 2. Back up

```sh
docker run --rm -v $STATE:/state -v $CREDENTIALS:/credentials -v "$PWD":/backup --entrypoint sh $OLD \
  -c 'umask 077; f=/backup/orkestr-beta.6.tgz; test -f /state/owner.json && test ! -e $f && tar -czf $f -C / state credentials && tar -tzf $f >/dev/null && echo "The backup is complete."'
```

Go on only if this prints `The backup is complete.` If it does not, check the names of
the volumes; if there is already a file `orkestr-beta.6.tgz`, rename it (it is never
replaced, and it can be incomplete) and try again. An Orkestr that was never connected to
a model has nothing to back up.
The file `orkestr-beta.6.tgz` is in the folder you are in. It contains your sign-ins,
so only the administrator (root) can read it. Keep it private.

## 3. Start the new version

- With `docker run`: remove the old container with `docker rm orkestr`, then use the
  command from the [release notes](../releases/v2.0.0-beta.7.md). Your data is in the volumes, not in the container.
- With Compose: the project has moved, so `git pull` in the old folder brings nothing
  new. Get a new copy and start it as in the [setup guide](docker.md#start). It finds
  the same volumes.

Your password stays the same. If you use Claude, the first start downloads Claude Code
from Anthropic; that takes a minute more. If that fails, Orkestr starts with Codex
only and says so in its log; restart it to try again.

## Go back

What you wrote after the backup is not in the old version. First stop the new version
(`docker rm -f orkestr`, or `docker compose -f packaging/oss/compose.yaml down`). Then put
the backup into new volumes and start the old version on them. Your current volumes stay
as they are.

```sh
docker run --rm -v orkestr-old-state:/state -v orkestr-old-credentials:/credentials \
  -v "$PWD":/backup --entrypoint tar $OLD -xzpf /backup/orkestr-beta.6.tgz -C /
docker run -d --name orkestr --cap-add SYS_PTRACE \
  -e ORKESTR_OSS_LOCAL_SETUP=1 -p 127.0.0.1:19822:19823 \
  -v orkestr-old-state:/state -v orkestr-old-credentials:/credentials $OLD
```

When you have seen your chats there, you may delete the volumes of the new version:
`docker volume rm $STATE $CREDENTIALS`.
