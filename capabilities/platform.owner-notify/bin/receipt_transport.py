"""Translate provider evidence into the router's terminal delivery outcomes."""
import hashlib
import json
import socket
import struct
import uuid

from router import DeliveryPending


class ReceiptTransport:
    confirmed_receipts = True

    def __init__(self, submit, lookup):
        self.submit = submit
        self.lookup = lookup

    def attempt(self, channel, destination, payload, items):
        notice_ids = [(row['key'], row['at'], row.get('prov_ref'), row.get('delivery_generation', 0))
                      for row in items]
        raw = json.dumps([channel, destination, payload, notice_ids], ensure_ascii=False,
                         sort_keys=True, separators=(',', ':')).encode()
        attempt = hashlib.sha256(raw).hexdigest()
        try:
            receipt = self.lookup(channel, attempt)
            if receipt is None:
                receipt = self.submit(channel, attempt, destination, payload)
            if (not isinstance(receipt, dict) or receipt.get('attempt') != attempt
                    or receipt.get('channel') != channel or receipt.get('destination') != destination):
                raise DeliveryPending
            terminal = 'committed' if channel == 'core' else 'delivered'
            if receipt.get('status') == 'rejected':
                return False, 'transport rejected'
            provider_id = receipt.get('provider_id')
            if receipt.get('status') != terminal or not isinstance(provider_id, str) or not provider_id:
                raise DeliveryPending
            if channel == 'core':
                return True, 'ok v2 ' + provider_id
            return True, 'sent ' + provider_id
        except (OSError, KeyError, TypeError, ValueError) as error:
            raise DeliveryPending from error

    def core(self, text, config, items):
        return self.attempt('core', config['threadId'], {'text': text}, items)

    def whatsapp(self, text, config, items):
        return self.attempt('whatsapp', config['chatId'], {'text': text}, items)

    def email(self, subject, text, config, items):
        return self.attempt('email', config['emailTo'], {'subject': subject, 'text': text}, items)

def gateway_transport(path, *, uid=0):
    """Use one protected local gateway peer for bound transport receipts."""
    def exchange(operation, channel, attempt, destination=None, payload=None):
        request = dict(operation=operation, channel=channel, attempt=attempt)
        if operation == 'submit':
            request.update(destination=destination, payload=payload)
        raw = json.dumps(request, ensure_ascii=False, separators=(',', ':')).encode()
        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as peer:
            peer.settimeout(4)
            peer.connect(path)
            _, actual_uid, _ = struct.unpack('3i', peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            if actual_uid != uid or peer.send(raw) != len(raw):
                raise OSError('owner_delivery_gateway_peer')
            data = peer.recv(8193)
            if not data or len(data) > 8192:
                raise ValueError('owner_delivery_gateway_reply')
        reply = json.loads(data)
        if channel == 'core' and reply and 'alert_status' in reply:
            receipt = reply.get('receipt') or {}
            event = 'owner:' + attempt
            if reply['alert_status'] == 'committed':
                post = reply['alert_post_ids'][event]
                if str(uuid.UUID(post)) != post or uuid.UUID(post).int == 0:
                    raise ValueError('owner_delivery_gateway_post')
                receipt = dict(receipt, status='committed', provider_id=post)
            elif reply['alert_status'] == 'refused':
                receipt = dict(receipt, status='rejected')
            return receipt
        return reply

    return ReceiptTransport(
        lambda channel, attempt, dest, payload: exchange('submit', channel, attempt, dest, payload),
        lambda channel, attempt: exchange('lookup', channel, attempt),
    )
