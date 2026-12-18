"""Answer the verified WhatsApp owner's /caps from the binding's Core view."""
import re
import uuid

from . import adapter_commands
from .rust_client import ClientError
from .switch_command import command_text as relay_command_text

COMMAND = re.compile(r"^(?ai:/caps)$")
ROUTE = "/capabilities/caps"
NAMESPACE = uuid.UUID("cc5f1c0c-39de-4e51-9699-a8f07b4f55c2")
DENIED = "Only the verified WhatsApp owner of this chat can use /caps."
UNAVAILABLE = "Capabilities are unavailable right now."


def capture(text, conversation):
    if relay_command_text(text, COMMAND) is not None:
        return {"kind": "caps", "text": "/caps", "conversation": conversation}
    return None


def read(client):
    try:
        _, response = client.request("GET", ROUTE)
    except (ClientError, OSError):
        return UNAVAILABLE
    text = response.get("text") if isinstance(response, dict) else None
    return text if isinstance(text, str) and text.strip() else UNAVAILABLE


def handle(worker, data, _recovering=False):
    allowed = (data.get("author") or {}).get("role") == "owner" and not data.get("origin")
    text = read(worker.client) if allowed else DENIED
    return adapter_commands.reply(worker.ledger, data, text, NAMESPACE, "", scrub_text=False)
