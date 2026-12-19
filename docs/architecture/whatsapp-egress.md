# Core WhatsApp egress

Core owns the logical output ID, the physical sender fence, dispatch attempts,
transport evidence and scoped reply files. A logical send is one part of a
durable output event. Redelivery and force-start replay use the original event
ID. Core compares the original audience and action and reuses the recorded send
IDs. The leaf handles the browser connection and reports structured observations.

## Dispatch and recovery

1. Preserve the authorized binding and permission revision with each ordered
   send part. Reserve one physical attempt durably before any transport write.
2. Check the current authenticated peer, shared binding, input and permission
   before handing the frame to the exclusive connection writer. Retire the
   grant on disconnect or an incomplete frame. A stale sender cannot write.
3. Persist correlated v1 receipts and provider ACKs by exact account, chat and
   provider ID. ACKs arriving early can settle the send once that mapping is
   recorded. A new authenticated epoch can settle an older attempt with an
   exact known provider ID.
4. Retry a bounded number of times after a correlated retryable refusal that
   occurred before the provider call. The same logical ID and payload survive
   restart. A timeout, disconnected browser or uncorrelated ACK leaves an
   ambiguous attempt held for reconciliation.

## Reply files

A reply references existing agent attachments by manifest and object ID. Core
checks the owner and conversation and verifies the content-addressed reply
export before recording the file part. The leaf receives the attachment
descriptor and opaque content reference. Each byte response requires the
current sender epoch, exact in-flight attempt and descriptor. Core checks
file length and digest again before releasing the bytes.

## Activation gate

The leaf can lose its correlated send result after the provider has accepted
a message. It records the provider message ID with the binding, send and
attempt IDs before it reports the result. A later provider ACK carries those
IDs, even under a new epoch. Core binds the provider ID to that exact attempt
once and then settles the send by provider ID. A different provider ID for
the same attempt is contradictory evidence and holds the send. Without the
correlation, an ACK settles a send only when Core already recorded the mapping
or knew the exact provider ID before invocation. An unresolved ambiguous send
holds the binding's later sends for 15 minutes after its last update. When a
later attempt proceeds, Core records the release and posts one notice in the
binding's conversation. The original send stays
ineligible for dispatch and can still settle through a correlated ACK.

The [route switch](whatsapp-route-switch.md) gives the account to exactly one
of Legacy and Core. No Core component dispatches sends or produces replies over
the leaf listener yet.

Apply 0141, 0142 and 0143 in separate release steps in order. The 0143 inverse
requires all six egress tables to be empty. The migration enrolls no sender.
