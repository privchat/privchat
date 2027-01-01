import unittest

from gate_msg_acceptance import sdk_recovery_spans


class RecoveryTiming(unittest.TestCase):
    def test_only_fixed_stages(self):
        log = (b"credential\nrestart_sdk connect elapsed_us 3\n"
               b"restart_sdk login elapsed_us 7\nrestart_sdk unknown elapsed_us 8\n")
        self.assertEqual(list(sdk_recovery_spans(log)), [("connect", 3, 3), ("login", 4, 7)])

    def test_missing_duplicate_or_regressing_observation(self):
        first = b"restart_sdk connect elapsed_us 3\n"
        for line in (first, b"restart_sdk authenticate elapsed_us 6",
                     b"restart_sdk login elapsed_us 2", b"restart_sdk login elapsed_us 8 token"):
            self.assertEqual(list(sdk_recovery_spans(first + line)), [("connect", 3, 3)])
        self.assertEqual(list(sdk_recovery_spans(b"restart_sdk login elapsed_us 10")), [])
