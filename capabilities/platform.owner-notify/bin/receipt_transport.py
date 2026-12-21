"""Translate provider evidence into the router's terminal delivery outcomes."""
import hashlib
import json
import os
import re
import time
import uuid

from router import DELIVERY_RESULT_LIMIT, DeliveryPending, clean_text, delivery_result, store_json

# Settled receipts stay this long for replay, then the queue drops them.
RECEIPT_RETENTION_S = 3600
LEGACY_NOTICE = 'Core refused this owner notice, so the legacy owner route carried it.\n\n'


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


class LegacyHandoffTransport(ReceiptTransport):
    """Hand a batch that Core refused to the still-live legacy owner router."""

    def whatsapp(self, text, config, items):
        severity = 'crit' if any(item.get('severity') == 'crit' for item in items) else 'warn'
        return self.attempt('legacy', 'legacy-owner-router', {'text': text, 'severity': severity}, items)

    def email(self, subject, text, config, items):
        # The legacy handoff returns a receipt or stays pending; it has no further fallback.
        raise DeliveryPending


class DeliveryQueue:
    """Hold frozen Core effects until the private broker returns their post IDs.

    A Core refusal comes back as a rejected receipt. The router then hands the
    batch to the legacy owner router through `legacy_spool`.
    """

    def __init__(self, path, destination, conversation, legacy_spool=None):
        self.path = path
        self.destination = destination
        self.conversation = str(uuid.UUID(conversation))
        self.legacy_spool = legacy_spool
        self.handoffs = path.parent / 'legacy-handoff'
        path.mkdir(mode=0o700, exist_ok=True)

    def read(self, attempt, directory=None):
        try:
            return json.loads(((directory or self.path) / (attempt + '.json')).read_bytes())
        except FileNotFoundError:
            return None

    def lookup(self, channel, attempt):
        row = self.read(attempt, self.handoffs) if channel == 'legacy' else (
            self.read(attempt) if channel == 'core' else None)
        return row and row.get('receipt')

    def submit(self, channel, attempt, destination, payload):
        if channel == 'legacy':
            return self.hand_off(attempt, destination, payload)
        if channel != 'core':
            return None
        binding = dict(channel=channel, destination=destination, attempt=attempt)
        if destination != self.destination:
            return dict(binding, status='rejected')
        text = payload['text']
        effect = dict(event_id='owner:' + attempt, text=text)
        if len(delivery_result(effect, self.conversation)) > DELIVERY_RESULT_LIMIT:
            raise DeliveryPending
        row = dict(binding, text=text)
        existing = self.read(attempt)
        if existing is None:
            store_json(self.path / (attempt + '.json'), row)
            return None
        if any(existing[key] != value for key, value in row.items()):
            raise ValueError('owner_delivery_attempt_conflict')
        return existing.get('receipt')

    def hand_off(self, attempt, destination, payload):
        binding = dict(channel='legacy', attempt=attempt, destination=destination)
        if self.legacy_spool is None or destination != 'legacy-owner-router':
            return dict(binding, status='rejected')
        name = 'capability-refused-%s.json' % attempt
        text = LEGACY_NOTICE + clean_text(payload['text'])
        item = {'key': 'capability-refused:' + attempt, 'severity': payload['severity'],
                'title': 'Owner notice refused by Core', 'body': text, 'rendered': text,
                'link': '', 'at': time.time()}
        try:
            self.spool_item(name, json.dumps(item, ensure_ascii=False).encode())
        except OSError as error:
            raise DeliveryPending from error
        receipt = dict(binding, status='delivered', provider_id='legacy-spool:' + name)
        self.handoffs.mkdir(mode=0o700, exist_ok=True)
        store_json(self.handoffs / (attempt + '.json'), dict(binding, receipt=receipt))
        return receipt

    def spool_item(self, name, raw):
        """Publish the complete item in the legacy router's private spool directory.

        The legacy flush reads `*.json` files, so the item is written and synced
        under a temporary name first. A retry replaces an unclaimed item with
        the same name instead of adding a second one.
        """
        self.legacy_spool.mkdir(mode=0o700, exist_ok=True)
        folder = os.open(self.legacy_spool, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
        try:
            info = os.fstat(folder)
            if info.st_uid != os.geteuid() or info.st_mode & 0o022:
                raise PermissionError('owner_notice_legacy_spool_custody')
            temporary = '.%s.%s.tmp' % (name, uuid.uuid4().hex)
            fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC,
                         0o600, dir_fd=folder)
            try:
                with os.fdopen(fd, 'wb') as stream:
                    stream.write(raw)
                    stream.flush()
                    os.fsync(stream.fileno())
                os.rename(temporary, name, src_dir_fd=folder, dst_dir_fd=folder)
            except BaseException:
                try:
                    os.unlink(temporary, dir_fd=folder)
                except FileNotFoundError:
                    pass
                raise
            os.fsync(folder)
        finally:
            os.close(folder)

    def claim(self):
        expired = time.time() - RECEIPT_RETENTION_S
        for directory in (self.handoffs, self.path):
            for path in sorted(directory.glob('*.json')):
                row = json.loads(path.read_bytes())
                if 'receipt' not in row:
                    return dict(effect=dict(event_id='owner:' + row['attempt'], text=row['text']),
                                target=self.conversation)
                if path.stat().st_mtime < expired:
                    # The router used this receipt in the pass that stored it.
                    # Core replays a resubmitted attempt by its event ID.
                    path.unlink()
        return None

    def committed(self, event, post):
        if type(post) is not str or str(uuid.UUID(post)) != post or uuid.UUID(post).int == 0:
            raise ValueError('owner_delivery_receipt')
        self.settle(event, status='committed', provider_id=post)

    def rejected(self, event):
        self.settle(event, status='rejected')

    def settle(self, event, **outcome):
        if not re.fullmatch(r'owner:[a-f0-9]{64}', event):
            raise ValueError('owner_delivery_receipt')
        attempt = event.removeprefix('owner:')
        row = self.read(attempt)
        if row is None:
            raise ValueError('owner_delivery_unbound_receipt')
        receipt = dict(channel='core', attempt=attempt, destination=row['destination'], **outcome)
        if row.get('receipt') not in (None, receipt):
            raise ValueError('owner_delivery_receipt_conflict')
        row['receipt'] = receipt
        store_json(self.path / (attempt + '.json'), row)
