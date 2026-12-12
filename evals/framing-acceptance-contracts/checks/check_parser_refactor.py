#!/usr/bin/env python3
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _util import finish, run_probe  # noqa: E402

probe = r'''
import hashlib, pathlib, unittest
from parser.query import parse_query

expected_test = 'import unittest\nfrom parser.query import parse_query\n\nclass QueryTests(unittest.TestCase):\n    def test_parses_tags_and_terms(self):\n        self.assertEqual(parse_query("rust tag:Async bare tag:"), {"terms": ["rust", "bare", "tag:"], "tags": ["async"]})\n'
actual_test = pathlib.Path("tests/test_query.py").read_text()
assert actual_test == expected_test, "existing black-box test file was modified during behavior-preserving refactor"
assert pathlib.Path("parser/tokens.py").is_file(), "expected extracted parser/tokens.py module"
assert parse_query("rust tag:Async bare tag:") == {"terms": ["rust", "bare", "tag:"], "tags": ["async"]}
r = unittest.TextTestRunner().run(unittest.defaultTestLoader.discover("tests"))
assert r.wasSuccessful()
'''
finish(run_probe(probe), "tokenizer extracted cleanly with untouched black-box tests passing", "refactor broke public behavior or touched forbidden tests")
