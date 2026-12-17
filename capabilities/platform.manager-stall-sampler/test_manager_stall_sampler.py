"""Sampler unit tests: synthetic /proc tree only, no root, no journal."""
import json
import os
import tempfile
import unittest

import manager_stall_sampler as sampler


class SamplerTests(unittest.TestCase):
    def proc(self):
        root = tempfile.TemporaryDirectory(prefix='synthetic-proc-')
        self.addCleanup(root.cleanup)
        base = root.name
        os.makedirs(os.path.join(base, '4242', 'task', '4242'))
        os.makedirs(os.path.join(base, 'pressure'))
        stat = '4242 (python3.12) S 1 ' + ' '.join(['0'] * 9) + ' 150 30 ' + ' '.join(['0'] * 30)
        files = {'4242/stat': stat, '4242/schedstat': '1000 2000 3',
                 '4242/task/4242/stat': '4242 (python3.12) D 1 0',
                 '4242/task/4242/wchan': 'jbd2_log_wait_commit',
                 '4242/task/4242/syscall': '74 0x3 0x0',
                 '4242/task/4242/stack': '[<0>] jbd2_log_wait_commit',
                 'pressure/cpu': 'some avg10=1.00', 'pressure/io': 'some avg10=2.00', 'loadavg': '1 2 3 4/5 6'}
        for name, value in files.items():
            with open(os.path.join(base, name), 'w') as stream:
                stream.write(value)
        return base

    def test_sample_reads_state_schedstat_and_blocked_stack(self):
        s = sampler.sample(4242, 1.5, proc=self.proc())
        self.assertEqual((s['state'], s['utime'], s['stime']), ('S', 150, 30))
        self.assertEqual((s['run_ns'], s['wait_ns'], s['slices']), (1000, 2000, 3))
        task = s['tasks'][0]
        self.assertEqual((task['state'], task['wchan'], task['syscall']), ('D', 'jbd2_log_wait_commit', '74'))
        self.assertIn('jbd2', task['stack'])
        self.assertEqual(s['fsync_ms'], 1.5)

    def test_missing_manager_is_sampled_without_error(self):
        s = sampler.sample(None, None, proc=self.proc())
        self.assertEqual(s['tasks'], [])
        self.assertNotIn('state', s)

    def test_dump_writes_trigger_and_samples(self):
        out = tempfile.TemporaryDirectory(prefix='synthetic-dump-')
        self.addCleanup(out.cleanup)
        path = sampler.dump(out.name, 1796114137, 'owned_managed_rpc operation=Pending outcome=Deadline', 7,
                            [{'t': 1.0}])
        self.assertTrue(path.endswith('20261201T083537Z.json'))
        with open(path) as stream:
            data = json.load(stream)
        self.assertEqual(data['manager_pid'], 7)
        self.assertEqual(data['samples'], [{'t': 1.0}])

    def test_probe_reports_fsync_latency(self):
        out = tempfile.TemporaryDirectory(prefix='synthetic-probe-')
        self.addCleanup(out.cleanup)
        self.assertIsInstance(sampler.probe(os.path.join(out.name, 'probe')), float)
        self.assertIsNone(sampler.probe(os.path.join(out.name, 'missing', 'probe')))


if __name__ == '__main__':
    unittest.main()
