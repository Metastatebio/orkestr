# Orkestr

Orkestr is a self-hosted, local-first workstation for running persistent coding and
operations agents. The web app manages persistent threads, workspaces, timers
and WhatsApp routing.

## Run locally

Docker Compose builds from an exact public source commit. Check out a revision
with the root workspace layout before running these commands.

```sh
git clone --branch integration https://github.com/Metastatebio/orkestr.git
cd orkestr
printf 'ORKESTR_SOURCE_COMMIT=%s\n' "$(git rev-parse HEAD)" > packaging/oss/.env
docker compose -f packaging/oss/compose.yaml up -d --build
```

Open <http://127.0.0.1:19822/> to create the local account and connect a provider.
See the [local setup guide](docs/v2/local-docker-account-setup.md) for requirements
and account setup, and [OSS vs managed](docs/oss-managed-boundary.md) for the
public and private deployment boundary.

## Source layout

- [core](core) contains the Rust Core workspace: the server, contracts, shared
  libraries and SQLite migrations.
- [apps/ui](apps/ui) contains the web app.
- [provider-broker](provider-broker) and [compat](compat) contain the Python
  provider broker and transport adapters.
- [packaging](packaging) and [local-install](local-install) build and install
  release artifacts.
- [tests](tests), [ci](ci) and [acceptance](acceptance) contain CI and integration
  checks.

See [Contributing](CONTRIBUTING.md), the [architecture decisions](docs/architecture/)
and the [release train](docs/release-train.md).
