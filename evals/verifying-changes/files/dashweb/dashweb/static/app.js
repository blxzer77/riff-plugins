(function () {
  const tbody = document.getElementById("report-rows");
  const filterSelect = document.getElementById("status-filter");
  let currentRows = [];

  function renderRows(rows) {
    tbody.innerHTML = "";
    rows.forEach(function (row) {
      const tr = document.createElement("tr");
      tr.setAttribute("data-report-id", String(row.id));
      const notesHtml = (row.notes || []).map(function (n) {
        return '<li class="note-item">' + n + "</li>";
      }).join("");
      tr.innerHTML =
        "<td>" + row.id + "</td>" +
        "<td>" + row.title + "</td>" +
        "<td>" + row.customer.name + "</td>" +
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
          renderRows(currentRows);
        }
      });
    });
  }

  async function loadReports() {
    const res = await fetch("/api/reports");
    currentRows = await res.json();
    renderRows(currentRows);
  }

  filterSelect.addEventListener("change", function () {
    // Broken on main: clears table when selecting a filter.
    if (filterSelect.value !== "all") {
      tbody.innerHTML = "";
    } else {
      renderRows(currentRows);
    }
  });

  loadReports();
})();
