# Back up and upgrade

Your chats and sign-ins are in two Docker volumes: `state` and `credentials`. A new
version takes over the same volumes and updates the database at its first start. An
older version cannot open an updated database, so make a backup first.

These commands are for the container named `orkestr` with the volumes `orkestr-state`
and `orkestr-credentials`. With Compose, the volumes are named `orkestr-v2-beta_state`
and `orkestr-v2-beta_credentials`; see the names with `docker volume ls`.

## Back up

```sh
docker stop -t 45 orkestr
docker run --rm -v orkestr-state:/state -v orkestr-credentials:/credentials \
  -v "$PWD":/backup --entrypoint tar "$(docker inspect --format '{{.Image}}' orkestr)" \
  -czf /backup/orkestr-backup.tgz -C / state credentials
```

The file `orkestr-backup.tgz` contains your sign-ins. Keep it private.

## Upgrade

1. Write down the version you run now: `docker inspect --format '{{.Config.Image}}' orkestr`.
2. Remove the container, not the volumes: `docker rm orkestr`.
3. Start the new version with the same `docker run` command and the new image name.
   With Compose: `git pull`, write the new commit to `.env` and run `up -d --build`
   as in the [setup guide](docker.md#start).

Your password stays the same. If you use Claude, the first start downloads Claude Code
from Anthropic; that takes a minute more. If that fails, Orkestr starts with Codex
only and says so in its log; restart it to try again.

## Go back

Put the backup into new, empty volumes and start the old version on them:

```sh
docker rm -f orkestr
docker volume rm orkestr-state orkestr-credentials
docker run --rm -v orkestr-state:/state -v orkestr-credentials:/credentials \
  -v "$PWD":/backup --entrypoint tar OLD_IMAGE -xzpf /backup/orkestr-backup.tgz -C /
```

Then run the old `docker run` command again. What you wrote after the backup is lost.
