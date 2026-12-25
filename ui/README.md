# UI assets

## Purpose

Browser assets for owner pages served by Core, and the file viewer of the web app.

## Entry points

- `owner/whatsapp-device-link/page.html` and `owner/whatsapp-device-link/page.js`
- `apps/server/src/whatsapp/device_link/mod.rs` serves both at `/api/v2/whatsapp-device-link`.
- `preview/viewer.mjs` is the file viewer; `preview/bundle.mjs` writes it into the UI bundle.
  See [the file viewer](../docs/v2/file-viewer.md).

## Depends on / used by

Core embeds the device-link assets at build time. The Settings link in `apps/ui` opens the owner page.
`apps/ui/scripts/bundle.sh` builds the viewer from the packages locked in `ci/browser-dependencies`,
and `apps/ui/src/attachments/message_files.mjs` opens it.

## Invariants

Core requires the owner browser session for the page and its script. The page uses Core's versioned API for relink operations.
The viewer treats every file as untrusted: no script from a file runs and nothing is loaded from another server.

## How to test

Run `node --test apps/ui/tests/device_link.test.mjs` with the pinned Puppeteer browser.
Run `node --test ui/preview/preview.test.mjs`, and `node ci/headless-file-preview.mjs` with `UI_BUNDLE_DIR` set.
