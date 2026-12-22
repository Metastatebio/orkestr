# UI assets

## Purpose

Browser assets for owner pages served by Core.

## Entry points

- `owner/whatsapp-device-link/page.html` and `owner/whatsapp-device-link/page.js`
- `apps/server/src/whatsapp/device_link/mod.rs` serves both at `/api/v2/whatsapp-device-link`.

## Depends on / used by

Core embeds the device-link assets at build time. The Settings link in `apps/ui` opens the owner page.

## Invariants

Core requires the owner browser session for the page and its script. The page uses Core's versioned API for relink operations.

## How to test

Run `node --test apps/ui/tests/device_link.test.mjs` with the pinned Puppeteer browser.
