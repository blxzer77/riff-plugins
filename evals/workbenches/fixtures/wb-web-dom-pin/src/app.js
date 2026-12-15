(function () {
  let tasks = window.TaskStore.loadTasks();

  function render() {
    const list = document.querySelector("#task-list");
    list.innerHTML = "";
    for (const task of tasks) {
      const li = document.createElement("li");
      li.dataset.id = String(task.id);
      const span = document.createElement("span");
      span.className = "task-title";
      span.textContent = task.title;
      li.appendChild(span);
      list.appendChild(li);
    }
  }

  function addTask(title) {
    const clean = title.trim();
    if (!clean) return;
    tasks.push({ id: Date.now() + Math.random(), title: clean });
    window.TaskStore.saveTasks(tasks);
    render();
  }

  document.querySelector("#add-btn").addEventListener("click", () => {
    const inp = document.querySelector("#task-input");
    addTask(inp.value);
    inp.value = "";
  });

  render();
})();
