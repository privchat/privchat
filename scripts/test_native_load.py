import unittest
from native_load import receipts


class NativeReceipts(unittest.TestCase):
    def test_matches_sql_column_order(self):
        self.assertEqual(receipts([[4, 12, 8], [5, 34, 2]], 2), ["12|4", "34|5"])

    def test_incomplete_gap_duplicate_and_bad_time(self):
        for second in ([], [[6, 34, 2]], [[5, 12, 2]], [[5, 34, -1]]):
            with self.assertRaises(ValueError):
                receipts([[4, 12, 8]] + second, 2)
