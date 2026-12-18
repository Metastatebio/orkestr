"""Translate provider evidence into the router's terminal delivery outcomes."""
import hashlib
import json
import re
import uuid

from router import DeliveryPending, store_json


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

class DeliveryQueue:
    """Hold frozen Core effects until the private broker returns their post IDs."""

    def __init__(self, path, destination, conversation):
        self.path = path
        self.destination = destination
        self.conversation = str(uuid.UUID(conversation))
        path.mkdir(mode=0o700, exist_ok=True)

    def read(self, attempt):
        try:
            return json.loads((self.path / (attempt + '.json')).read_bytes())
        except FileNotFoundError:
            return None

    def lookup(self, channel, attempt):
        row = self.read(attempt) if channel == 'core' else None
        return row and row.get('receipt')

    def submit(self, channel, attempt, destination, payload):
        if channel != 'core':
            return None
        binding = dict(channel=channel, destination=destination, attempt=attempt)
        if destination != self.destination:
            return dict(binding, status='rejected')
        text = payload['text']
        effect = dict(event_id='owner:' + attempt, text=text)
        wire = json.dumps(dict(operator_alerts=[effect], owner_delivery_target=self.conversation),
                          ensure_ascii=False, separators=(',', ':')).encode()
        if len(wire) > 6000:
            raise DeliveryPending
        row = dict(binding, text=text)
        existing = self.read(attempt)
        if existing is None:
            store_json(self.path / (attempt + '.json'), row)
            return None
        if any(existing[key] != value for key, value in row.items()):
            raise ValueError('owner_delivery_attempt_conflict')
        return existing.get('receipt')

    def claim(self):
        for path in sorted(self.path.glob('*.json')):
            row = json.loads(path.read_bytes())
            if 'receipt' not in row:
                return dict(effect=dict(event_id='owner:' + row['attempt'], text=row['text']),
                            target=self.conversation)
        return None

    def committed(self, event, post):
        if not re.fullmatch(r'owner:[a-f0-9]{64}', event) or str(uuid.UUID(post)) != post or uuid.UUID(post).int == 0:
            raise ValueError('owner_delivery_receipt')
        attempt = event.removeprefix('owner:')
        row = self.read(attempt)
        if row is None:
            raise ValueError('owner_delivery_unbound_receipt')
        receipt = dict(channel='core', attempt=attempt, destination=row['destination'],
                       status='committed', provider_id=post)
        if row.get('receipt') not in (None, receipt):
            raise ValueError('owner_delivery_receipt_conflict')
        row['receipt'] = receipt
        store_json(self.path / (attempt + '.json'), row)
