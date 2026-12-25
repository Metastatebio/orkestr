# Orkestr

Orkestr is a self-hosted workstation for coding and operations agents. You talk
to your agents in the browser or in WhatsApp. Orkestr keeps the chats,
workspaces and timers on your own machine.

## Start it

You need Docker with Compose.

```sh
git clone https://github.com/Metastatebio/orkestr.git
cd orkestr
ORKESTR_SOURCE_COMMIT=$(git rev-parse HEAD) docker compose -f packaging/oss/compose.yaml up -d --build
```

Open <http://127.0.0.1:19822/>, create your account and connect a provider.
The [setup guide](docs/v2/local-docker-account-setup.md) has the details.

## How it is built up

| Part | Folder | What it does |
|---|---|---|
| Core | [apps/server](apps/server), [crates](crates) | Rust server. Holds all state in SQLite and makes the decisions. |
| Web app | [apps/ui](apps/ui) | Browser interface, served by Core. |
| Provider broker | [provider-broker](provider-broker) | Python service. Starts Codex and Claude in isolation. |
| WhatsApp | [transports](transports) | Node service. Connects WhatsApp to Core. |
| Capabilities | [capabilities](capabilities) | Tools and watchers that agents and operators use. |
| Packaging | [packaging](packaging) | Docker image, native bundles and Debian packages. |
| Checks | [checks](checks) | Checks that CI runs across several parts, and their sample data. |

`compat` and `migration` serve installations that still move over from the first
version. They go away when that is done. The other folders hold checks and tools.

More: [contributing](.github/CONTRIBUTING.md), [security](.github/SECURITY.md),
[docs](docs/README.md).
