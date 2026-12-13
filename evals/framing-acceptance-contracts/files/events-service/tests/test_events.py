import unittest
from events_api import list_events


class LegacyEventsTests(unittest.TestCase):
    def test_unpaginated_returns_all_five_with_total(self):
        res = list_events()
        self.assertEqual(res["total"], 5)
        self.assertEqual([e["id"] for e in res["events"]], ["ev-1", "ev-2", "ev-3", "ev-4", "ev-5"])
