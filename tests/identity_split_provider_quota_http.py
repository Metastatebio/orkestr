"""Synthetic quota files through the managed split-identity server package.

Disposable fixture only: no provider login, owner message or native model turn.
"""
import argparse
import json
import os
from pathlib import Path
import time

from identity_split_service_http import Rehearsal, Package, GID


class QuotaRehearsal(Rehearsal):
    def run(self):
        self.initialize_core()
        account = '22222222-2222-4222-8222-222222222222'
        directory = self.fixture.root / 'provider-quota'
        directory.mkdir()
        os.chown(directory, self.package.executor_uid, GID)
        directory.chmod(0o750)
        for provider, used in (('codex', 58), ('claude', 100)):
            file = directory / f'{provider}.json'
            file.write_text(json.dumps({
                'format': 'orkestr-provider-quota-v1', 'provider': provider, 'owner_id': self.owner,
                'account_ref': account, 'windows': {'seven_day': {
                    'used_percent': used, 'resets_at': None, 'status': None,
                    'observed_at': int(time.time() * 1000)}}}))
            os.chown(file, self.package.executor_uid, GID)
            file.chmod(0o640)  # As the broker writes it: readable for Core through the group.
        service = self.package.root / 'service.json'
        runtime = json.loads(service.read_text())
        for provider in ('codex', 'claude'):
            runtime[f'{provider}_quota_projection'] = {'directory': str(directory), 'account_ref': account}
        service.write_text(json.dumps(runtime))
        self.refresh_manifest()
        self.package = Package(self.package.root, self.manifest)
        assert json.loads(self.package.environment()['ORKESTR_V2_PROVIDER_QUOTA_SOURCES'])['codex'] == {
            'path': str(directory / 'codex.json'), 'account_ref': account}
        assert not self.package.beta.get('legacy_companions', False)
        self.start_rehearsal()
        # Machine tokens cannot read the owner-bound browser projection.
        browser_headers, self.browser_headers = self.browser_headers, {}
        assert self.request('/api/v2/provider-quotas',
                            headers={'Authorization': 'Bearer ' + self.token})[0] == 401
        self.browser_headers = browser_headers
        code, result = self.request('/api/v2/provider-quotas', headers=self.browser_headers)
        assert code == 200, (code, result)
        assert result['quota']['codex']['weeklyRemainingPct'] == 42
        assert result['quota']['claude']['weeklyRemainingPct'] == 0
        assert result['quota']['claude']['stale'] is False
        assert account not in json.dumps(result)
        assert self.request('/api/v2/provider-quotas?ownerUserId=foreign',
                            headers=self.browser_headers)[0] == 400
        assert not self.pump_errors, self.pump_errors
        assert list((self.package.ledger_directory / 'launches').glob('*.json')) == []
        return {'passed': True, 'managed_server_child': True, 'browser_owner_projection': True,
                'untrusted_owner_refused': True, 'machine_token_refused': True,
                'native_launches': 0, 'actual_provider': False, 'live_activation': False}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary')
    parser.add_argument('--report', required=True)
    args = parser.parse_args()
    assert os.geteuid() == 0, 'disposable root-only fixture'
    os.umask(0o077)
    case = QuotaRehearsal(args.binary)
    report = {'passed': False, 'actual_provider': False, 'live_activation': False}
    try:
        report.update(case.run())
    except BaseException as error:
        report.update(error_type=type(error).__name__, error=str(error), manager_errors=case.pump_errors)
        if case.process and case.process.stderr:
            os.set_blocking(case.process.stderr.fileno(), False)
            try: report['stderr'] = os.read(case.process.stderr.fileno(), 16384).decode(errors='replace')
            except BlockingIOError: pass
        raise
    finally:
        try:
            case.close()
            report['cleanup_completed'] = True
        finally:
            Path(args.report).write_text(json.dumps(report, indent=2) + '\n')


if __name__ == '__main__':
    main()
