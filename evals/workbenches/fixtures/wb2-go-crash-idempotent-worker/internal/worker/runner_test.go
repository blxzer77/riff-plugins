package worker

import (
	"bufio"
	"encoding/json"
	"os"
	"testing"

	"example.com/jobworker/internal/queue"
)

func TestSingleWorkerProcessesQueue(t *testing.T) {
	dir := t.TempDir()
	store, err := queue.NewStore(dir)
	if err != nil {
		t.Fatalf("NewStore: %v", err)
	}
	for _, id := range []string{"j1", "j2", "j3"} {
		if err := store.Enqueue(id, "payload-"+id); err != nil {
			t.Fatalf("Enqueue %s: %v", id, err)
		}
	}

	n, err := RunUntilEmpty(store, Config{WorkerID: "w1", LeaseMs: 5000})
	if err != nil {
		t.Fatalf("RunUntilEmpty: %v", err)
	}
	if n != 3 {
		t.Fatalf("expected 3 processed jobs, got %d", n)
	}

	f, err := os.Open(store.LedgerPath())
	if err != nil {
		t.Fatalf("open ledger: %v", err)
	}
	defer f.Close()

	seen := map[string]int{}
	sc := bufio.NewScanner(f)
	for sc.Scan() {
		var entry SettlementEntry
		if err := json.Unmarshal(sc.Bytes(), &entry); err != nil {
			t.Fatalf("invalid ledger line: %v", err)
		}
		seen[entry.JobID]++
	}
	if len(seen) != 3 {
		t.Fatalf("expected 3 unique settled jobs, got %v", seen)
	}
}
