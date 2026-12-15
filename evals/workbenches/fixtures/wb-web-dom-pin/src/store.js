(function (root) {
  const STORAGE_KEY = "task-board-items-v1";

  function loadTasks() {
    try {
      const raw = root.localStorage.getItem(STORAGE_KEY);
      if (!raw) return [];
      const parsed = JSON.parse(raw);
      return Array.isArray(parsed) ? parsed : [];
    } catch {
      return [];
    }
  }

  function saveTasks(tasks) {
    root.localStorage.setItem(STORAGE_KEY, JSON.stringify(tasks));
  }

  root.TaskStore = {
    STORAGE_KEY,
    loadTasks,
    saveTasks,
  };
})(window);
