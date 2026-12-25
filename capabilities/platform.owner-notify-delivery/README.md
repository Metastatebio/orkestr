# platform.owner-notify-delivery

The scheduled runner takes one frozen Core delivery from the owner notice
ingress and returns it as a dispatch operator alert. Core admits the exact
text and stable event ID in the watcher settlement transaction. The Root
gateway passes the committed post ID back to ingress, or a rejected receipt
when Core or the gateway refuses the batch. A crash or uncertain reply leaves
the same effect pending and Core returns the original post ID on retry.

Bind the dedicated producer identity with notice kind `core-delivery`, and
review the capability's grant, package, watcher and owner-thread route
together. The package is proposed and defaults to deny.
