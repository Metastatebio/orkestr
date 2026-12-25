# Transports

## Purpose

Transport leaves exchange provider data with Core through the versioned service contracts.

## Entry points

- [WhatsApp Web](whatsapp-web/README.md) connects an existing browser session to Core.

## Depends on / used by

Core owns the wire contracts, product state and authorization. Transport leaves depend on their provider libraries.

## Invariants

Keep account data and credentials outside the checkout. Forward payloads and provider observations with their original identity.

## How to test

Run the targeted checks in the transport README.
