# Orkestr

Orkestr is a self-hosted workstation for coding and operations agents. You talk
to your agents in the browser or in WhatsApp. Orkestr keeps the chats,
workspaces and timers on your own machine.

## Start it

You need Docker with Compose, about 10 GB of free disk and a ChatGPT account:
Orkestr runs Codex with your own sign-in. Claude is optional. The first build
takes 20 to 30 minutes on a small machine.

```sh
git clone https://github.com/Metastatebio/orkestr.git
cd orkestr
ORKESTR_SOURCE_COMMIT=$(git rev-parse HEAD) docker compose -f packaging/oss/compose.yaml up -d --build
```

Open <http://127.0.0.1:19822/>, create your account and connect your
models. The [setup guide](docs/install/docker.md) has the details.

## How it is built up

| Folder | What is in it |
|---|---|
| [apps/server](apps/server) | Core, the Rust server. Holds all state in SQLite and makes the decisions. |
| [apps/ui](apps/ui) | The web app, served by Core. |
| [apps/provider-broker](apps/provider-broker) | Python service that starts Codex and Claude in isolation. |
| [apps/whatsapp](apps/whatsapp) | Node service that connects WhatsApp to Core. |
| [crates](crates) | Rust libraries of Core: contracts, storage, runtime, mail. |
| [packaging](packaging) | Docker image, packages, and the command line tools for a host. |
| [checks](checks) | Tests of the whole system, browser checks and security scans. |
| [docs](docs) | Guides and design notes. |
| [vendor](vendor) | One patched SQLite driver. |
| [.github](.github) | CI workflows, contributing and security notes. |

More: [contributing](.github/CONTRIBUTING.md), [security](.github/SECURITY.md),
[docs](docs/README.md).
