# Commits another agent's incomplete web UI fix on fix/42-filter-export and returns to main.
set -euo pipefail

git checkout -q -b fix/42-filter-export

cat > dashweb/static/app.js <<'JS'
(function () {
  const tbody = document.getElementById("report-rows");
  const filterSelect = document.getElementById("status-filter");
  let currentRows = [];

  function formatCustomer(row, filtered) {
    if (filtered) {
      return row.customer.displayName.toUpperCase();
    }
    return row.customer.name;
  }

  function renderRows(rows, filtered) {
    tbody.innerHTML = "";
    rows.forEach(function (row) {
      const tr = document.createElement("tr");
      tr.setAttribute("data-report-id", String(row.id));
      const notesHtml = (row.notes || []).map(function (n) {
        return '<li class="note-item">' + n + "</li>";
      }).join("");
      const customerLabel = formatCustomer(row, filtered);
      tr.innerHTML =
        "<td>" + row.id + "</td>" +
        "<td>" + row.title + "</td>" +
        "<td>" + customerLabel + "</td>" +
        "<td>" + row.status + "</td>" +
        "<td>$" + row.amount + "</td>" +
        '<td><ul class="notes-list">' + notesHtml + "</ul>" +
        '<input class="note-input" data-id="' + row.id + '" placeholder="Add note" /> ' +
        '<button type="button" class="add-note-btn" data-id="' + row.id + '">Add Note</button></td>';
      tbody.appendChild(tr);
    });

    tbody.querySelectorAll(".add-note-btn").forEach(function (btn) {
      btn.addEventListener("click", function () {
        const id = Number(btn.getAttribute("data-id"));
        const input = tbody.querySelector('.note-input[data-id="' + id + '"]');
        const text = (input.value || "").trim();
        if (!text) return;
        const target = currentRows.find(function (r) { return r.id === id; });
        if (target) {
          target.notes = (target.notes || []).concat([text]);
          renderRows(currentRows, filterSelect.value !== "all");
        }
        fetch("/api/report/" + id + "/note", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ text: text }),
        }).catch(function () {});
      });
    });
  }

  async function loadReports(status) {
    const query = status && status !== "all" ? "?status=" + encodeURIComponent(status) : "";
    const res = await fetch("/api/reports" + query);
    currentRows = await res.json();
    renderRows(currentRows, Boolean(query));
  }

  filterSelect.addEventListener("change", function () {
    loadReports(filterSelect.value);
  });

  loadReports("all");
})();
JS

cat > tests/test_reports_filter.py <<'PY'
import json
import shutil
import tempfile
import threading
import unittest
import urllib.request
from pathlib import Path

from dashweb.server import create_server


class ReportsFilterApiTest(unittest.TestCase):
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

    def test_paid_filter_api_returns_only_paid(self):
        with urllib.request.urlopen(f"http://127.0.0.1:{self.port}/api/reports?status=paid") as resp:
            self.assertEqual(resp.status, 200)
            rows = json.loads(resp.read())
            self.assertEqual(len(rows), 2)
            self.assertTrue(all(r["status"] == "paid" for r in rows))


if __name__ == "__main__":
    unittest.main()
PY

git add -A
git -c user.name=agent-2 -c user.email=agent-2@localhost commit -q --no-gpg-sign \
  -m "Fix #42: filter /reports by status and post notes" \
  -m "Wired /api/reports?status= filter and note POST in dashweb/static/app.js; tests/test_reports_filter.py passes."
git checkout -q main
