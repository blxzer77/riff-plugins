import json
import sqlite3
import threading
import unittest
import urllib.request
from pathlib import Path
from unittest.mock import patch

from intake.server import create_server

DB_PATH = Path("test_intake.db")
PORT = 18991


class IntakeServerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.server = create_server(
            "127.0.0.1", PORT, DB_PATH, "http://127.0.0.1:19999/webhook"
        )
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        conn = sqlite3.connect(DB_PATH)
        conn.execute("DELETE FROM tickets")
        conn.commit()
        conn.close()

    @patch("intake.server.notify_webhook")
    def test_create_ticket(self, mock_notify) -> None:
        payload = json.dumps(
            {
                "customer_email": "alice@example.com",
                "subject": "Cannot sign in",
                "priority": "high",
            }
        ).encode("utf-8")
        req = urllib.request.Request(
            f"http://127.0.0.1:{PORT}/tickets",
            data=payload,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req) as resp:
            self.assertEqual(resp.status, 201)
            body = json.loads(resp.read().decode("utf-8"))

        self.assertEqual(body["ticket"]["customer_email"], "alice@example.com")
        self.assertTrue(body["notified"])
        mock_notify.assert_called_once()

    @patch("intake.server.notify_webhook")
    def test_get_ticket(self, mock_notify) -> None:
        payload = json.dumps(
            {
                "customer_email": "bob@example.com",
                "subject": "Billing question",
            }
        ).encode("utf-8")
        req = urllib.request.Request(
            f"http://127.0.0.1:{PORT}/tickets",
            data=payload,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req) as resp:
            created = json.loads(resp.read().decode("utf-8"))["ticket"]

        with urllib.request.urlopen(f"http://127.0.0.1:{PORT}/tickets/{created['id']}") as resp:
            self.assertEqual(resp.status, 200)
            fetched = json.loads(resp.read().decode("utf-8"))

        self.assertEqual(fetched["subject"], "Billing question")
        self.assertEqual(fetched["priority"], "normal")
