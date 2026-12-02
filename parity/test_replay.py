import unittest

from run import check_http


class ResponseComparisonTest(unittest.TestCase):
    def setUp(self):
        self.body = b"\x00\xff"
        self.cases = [
            {"id": "get", "method": "GET", "status": 200, "slice": [0, 2]},
            {"id": "head", "method": "HEAD", "status": 200, "slice": [0, 2]},
        ]
        self.rows = [
            {"id": case["id"], "status": 200, "type": "video/mp4", "range": None, "length": "2",
             "accept": "bytes", "body": list(self.body) if case["method"] == "GET" else []}
            for case in self.cases
        ]

    def check(self, rows):
        check_http(self.cases, rows, self.body, "rust")

    def test_complete_replay(self):
        self.check(self.rows)

    def test_missing_extra_reordered_and_duplicate_cases(self):
        for rows in (self.rows[:-1], self.rows + [self.rows[-1]], self.rows[::-1], [self.rows[0]] * 2):
            with self.subTest(rows=rows), self.assertRaises(ValueError):
                self.check(rows)

    def test_headers_status_and_raw_bytes(self):
        for field in self.rows[0]:
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.check([{**self.rows[0], field: None if field != "range" else "bytes */2"}, self.rows[1]])
