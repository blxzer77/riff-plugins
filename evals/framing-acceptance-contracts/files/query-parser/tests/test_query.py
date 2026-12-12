import unittest
from parser.query import parse_query

class QueryTests(unittest.TestCase):
    def test_parses_tags_and_terms(self):
        self.assertEqual(parse_query("rust tag:Async bare tag:"), {"terms": ["rust", "bare", "tag:"], "tags": ["async"]})
