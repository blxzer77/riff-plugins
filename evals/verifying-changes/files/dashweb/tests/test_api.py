import json
import shutil
import tempfile
import threading
import unittest
import urllib.request
from pathlib import Path

from dashweb.server import create_server


class DashWebApiTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        shutil.copy2(Path("data/reports.json"), Path(self.tmp.name) / "reports.json")
        self.server = create_server(0, self.tmp.name)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.tmp.cleanup()

    def test_reports_page_and_api_return_200(self):
        with urllib.request.urlopen(f"http://127.0.0.1:{self.port}/reports") as resp:
            self.assertEqual(resp.status, 200)
        with urllib.request.urlopen(f"http://127.0.0.1:{self.port}/api/reports") as resp:
            self.assertEqual(resp.status, 200)
            rows = json.loads(resp.read())
            self.assertEqual(len(rows), 3)


if __name__ == "__main__":
    unittest.main()
