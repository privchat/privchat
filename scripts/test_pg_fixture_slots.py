import tempfile
import unittest
from unittest.mock import patch

import pg_fixture_slots as slots


class FixtureSlots(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        for stub in (patch.object(slots.sys, "platform", "darwin"),
                     patch.object(slots.tempfile, "gettempdir", return_value=tmp.name)):
            stub.start()
            self.addCleanup(stub.stop)

    def test_count_only_segments(self):
        table = "IPC status\nT ID KEY\nShared Memory:\nm 1 x\n m 2 y\n"
        with patch.object(slots.subprocess, "check_output", side_effect=[b"32", table]):
            self.assertEqual(slots.free_slots(), 30)
        with patch.object(slots.subprocess, "check_output", side_effect=[b"32", ""]):
            with self.assertRaises(RuntimeError):
                slots.free_slots()

    def test_pair_does_not_start_with_one_slot(self):
        with patch.object(slots, "free_slots", return_value=1):
            with self.assertRaisesRegex(TimeoutError, "needs 2"):
                with slots.startup(True, timeout=0):
                    self.fail()
            with slots.startup(False, timeout=0):
                pass

    def test_release_after_exception(self):
        with patch.object(slots, "free_slots", return_value=2):
            with self.assertRaisesRegex(ValueError, "startup failed"):
                with slots.startup(True):
                    with self.assertRaisesRegex(TimeoutError, "another fixture"):
                        with slots.startup(False, timeout=0):
                            self.fail()
                    raise ValueError("startup failed")
            with slots.startup(True, timeout=0):
                pass

    def test_wait_and_recheck(self):
        with patch.object(slots, "free_slots", side_effect=[1, 2]), patch.object(slots.time, "sleep") as sleep:
            with slots.startup(True):
                sleep.assert_called_once()

    def test_other_platform_does_not_probe(self):
        with patch.object(slots.sys, "platform", "linux"), patch.object(slots, "free_slots") as probe:
            with slots.startup(True):
                probe.assert_not_called()
