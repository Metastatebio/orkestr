import hashlib
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import artifact_custody as custody
import produce_product_debs as producer

SHA = '1' * 64
NAME = 'debs-91-2'
HEADER = (custody.UPLOADER, f'  name: {NAME}', '##[endgroup]')
DIGEST = f'SHA256 digest of uploaded artifact zip is {SHA}'
FINAL = f'Artifact {NAME}.zip successfully finalized. Artifact ID 40'


def log(*lines):
    return ''.join(f'2026-12-18T10:00:00.0000000Z {line}\n' for line in lines).encode()


class ArchiveInventoryTest(unittest.TestCase):
    def setUp(self):
        from tempfile import TemporaryDirectory

        self.work = Path(self.enterContext(TemporaryDirectory()))
        self.archive = self.work / 'release.zip'
        self.target = self.work / 'stage'

    def write_archive(self, members):
        from zipfile import ZipFile

        with ZipFile(self.archive, 'w') as bundle:
            for name, payload in members.items():
                bundle.writestr(name, payload)

    def test_unpack_preserves_the_complete_nested_inventory(self):
        import stat

        files = {
            'image/manifest.json': b'{"image":"synthetic"}\n',
            'image/blobs/layer.tar': b'\x00fixture\xff',
            'receipt.json': b'{"source":"fixture"}\n',
        }
        self.write_archive({'image/': b'', 'empty/': b'', **files})

        custody.unpack(self.archive, self.target)

        directories = {'image', 'image/blobs', 'empty'}
        inventory = {path.relative_to(self.target).as_posix(): path for path in self.target.rglob('*')}
        self.assertEqual(inventory.keys(), directories | files.keys())
        for name in sorted(directories):
            with self.subTest(directory=name):
                self.assertTrue(stat.S_ISDIR(inventory[name].lstat().st_mode))
        for name, payload in files.items():
            with self.subTest(file=name):
                path = inventory[name]
                self.assertTrue(stat.S_ISREG(path.lstat().st_mode))
                self.assertEqual(path.read_bytes(), payload)

    def test_unpack_refuses_two_members_with_the_same_inventory_path(self):
        self.write_archive({'image/manifest.json': b'first',
                            'image/./manifest.json': b'second'})

        with self.assertRaisesRegex(ValueError, 'unexpected artifact member'):
            custody.unpack(self.archive, self.target)

        self.assertEqual((self.target / 'image/manifest.json').read_bytes(), b'first')


class ImagePolicyTest(unittest.TestCase):
    queue = {'event': 'merge_group', 'run_branch': 'gh-readonly-queue/integration/pr-42-' + 'a' * 40}
    push = {'event': 'push', 'run_branch': 'integration'}

    def test_native_archives_keep_queue_and_push_roles_distinct(self):
        modern = 'b' * 40
        self.assertFalse(producer.verify_image_policy(modern, {**self.queue, 'rollback_baseline': True, 'debian': {}}))
        self.assertFalse(producer.verify_image_policy(modern, {**self.push, 'debian': {}}))
        for policy in ({**self.queue, 'debian': {}}, {**self.queue, 'rollback_baseline': True},
                       {**self.push, 'debian': {}, 'rollback_baseline': True},
                       {**self.queue, 'run_branch': 'integration', 'rollback_baseline': True, 'debian': {}}):
            with self.subTest(policy=policy), self.assertRaises(ValueError):
                producer.verify_image_policy(modern, policy)

    def test_legacy_repack_stays_source_pinned(self):
        self.assertTrue(producer.verify_image_policy(producer.build_debs.LEGACY_BASELINE, self.queue))
        with self.assertRaises(ValueError):
            producer.verify_image_policy('b' * 40, self.queue)

class UploadEvidenceTest(unittest.TestCase):
    def test_exact_pinned_uploader_binds_id_and_digest(self):
        self.assertEqual(custody.upload_evidence(log(*HEADER, DIGEST, FINAL), NAME), (40, SHA))

    def test_digest_cannot_cross_upload_steps(self):
        with self.assertRaises(ValueError):
            custody.upload_evidence(log(*HEADER, DIGEST, *HEADER, FINAL), NAME)

    def test_unrelated_or_duplicate_outputs_are_refused(self):
        for lines in (
            (DIGEST, FINAL),
            (*HEADER, DIGEST, FINAL, *HEADER, DIGEST, FINAL),
            (custody.UPLOADER, '  name: different-artifact', '##[endgroup]', DIGEST, FINAL),
        ):
            with self.subTest(lines=lines), self.assertRaises(ValueError):
                custody.upload_evidence(log(*lines), NAME)


class DownloadEvidenceTest(unittest.TestCase):
    repo = 'example/release-fixture'
    payload = b'synthetic archive bytes'
    sha = hashlib.sha256(payload).hexdigest()
    policy = {'run_id': 91, 'run_attempt': 2, 'head': 'a' * 40, 'repository_id': 23, 'job_id': 17}
    artifact = {'name': NAME, 'id': 40, 'sha256': sha}
    evidence = log(*HEADER, f'SHA256 digest of uploaded artifact zip is {sha}', FINAL)
    metadata = {
        'name': NAME, 'id': 40, 'digest': f'sha256:{sha}', 'expired': False,
        'workflow_run': {'id': 91, 'head_sha': 'a' * 40, 'repository_id': 23, 'head_repository_id': 23},
    }

    def test_records_reviewed_identity_and_written_bytes(self):
        with tempfile.TemporaryDirectory() as directory:
            target = Path(directory) / 'archive.zip'
            with (
                patch.object(custody, 'read_api', return_value=self.metadata) as read,
                patch.object(custody, 'request', side_effect=lambda _repo, _path, path: path.write_bytes(self.payload)) as request,
            ):
                receipt = custody.download(self.repo, self.policy, self.evidence, self.artifact, target)
            read.assert_called_once_with(self.repo, 'artifacts/40')
            request.assert_called_once_with(self.repo, 'artifacts/40/zip', target)
            self.assertEqual(target.read_bytes(), self.payload)
            self.assertEqual(receipt, {
                'run_id': 91, 'run_attempt': 2, 'job_id': 17, 'conclusion': 'success',
                'artifact_id': 40, 'artifact_sha256': self.sha,
            })

    def test_refuses_expired_or_mismatched_metadata_before_download(self):
        for metadata in (
            {**self.metadata, 'expired': True},
            {**self.metadata, 'workflow_run': {**self.metadata['workflow_run'], 'id': 92}},
        ):
            with (
                self.subTest(metadata=metadata),
                patch.object(custody, 'read_api', return_value=metadata),
                patch.object(custody, 'request') as request,
                self.assertRaisesRegex(ValueError, 'artifact metadata mismatch'),
            ):
                custody.download(self.repo, self.policy, self.evidence, self.artifact, Path('unused.zip'))
            request.assert_not_called()

    def test_refuses_bytes_that_do_not_match_the_reviewed_digest(self):
        with tempfile.TemporaryDirectory() as directory:
            target = Path(directory) / 'archive.zip'
            with (
                patch.object(custody, 'read_api', return_value=self.metadata),
                patch.object(custody, 'request', side_effect=lambda _repo, _path, path: path.write_bytes(b'other archive')),
                self.assertRaisesRegex(ValueError, 'downloaded archive digest mismatch'),
            ):
                custody.download(self.repo, self.policy, self.evidence, self.artifact, target)


if __name__ == '__main__':
    unittest.main()
