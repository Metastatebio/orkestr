"""Translate provider evidence into the router's terminal delivery outcomes."""
import hashlib
import json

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
