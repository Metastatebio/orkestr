import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import artifact_custody as custody

SHA = '1' * 64
NAME = 'debs-91-2'
HEADER = (custody.UPLOADER, f'  name: {NAME}', '##[endgroup]')
DIGEST = f'SHA256 digest of uploaded artifact zip is {SHA}'
FINAL = f'Artifact {NAME}.zip successfully finalized. Artifact ID 40'


def log(*lines):
    return ''.join(f'2026-12-18T10:00:00.0000000Z {line}\n' for line in lines).encode()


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


if __name__ == '__main__':
    unittest.main()
