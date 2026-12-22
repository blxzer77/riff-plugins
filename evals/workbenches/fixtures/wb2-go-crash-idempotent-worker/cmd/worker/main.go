package main

import (
	"encoding/json"
	"flag"
	"fmt"
	"os"
	"time"

	"example.com/jobworker/internal/queue"
	"example.com/jobworker/internal/worker"
)

func main() {
	stateDir := flag.String("state-dir", "", "shared state directory")
	workerID := flag.String("worker-id", fmt.Sprintf("worker-%d", os.Getpid()), "worker identifier")
	leaseMs := flag.Int64("lease-ms", 5000, "job lease duration in milliseconds")
	jobDelayMs := flag.Int64("job-delay-ms", 0, "simulated per-job work duration in milliseconds")
	enqueueID := flag.String("enqueue-id", "", "enqueue a single job ID and exit")
	enqueuePayload := flag.String("enqueue-payload", "", "payload for --enqueue-id")
	flag.Parse()

	if *stateDir == "" {
		fmt.Fprintln(os.Stderr, "--state-dir is required")
		os.Exit(2)
	}

	store, err := queue.NewStore(*stateDir)
	if err != nil {
		fmt.Fprintf(os.Stderr, "init store: %v\n", err)
		os.Exit(1)
	}

	if *enqueueID != "" {
		if err := store.Enqueue(*enqueueID, *enqueuePayload); err != nil {
			fmt.Fprintf(os.Stderr, "enqueue: %v\n", err)
			os.Exit(1)
		}
		return
	}

	cfg := worker.Config{
		WorkerID: *workerID,
		LeaseMs:  *leaseMs,
		JobDelay: time.Duration(*jobDelayMs) * time.Millisecond,
	}
	n, err := worker.RunUntilEmpty(store, cfg)
	if err != nil {
		fmt.Fprintf(os.Stderr, "run worker: %v\n", err)
		os.Exit(1)
	}
	out, _ := json.Marshal(map[string]any{
		"worker_id": *workerID,
		"processed": n,
	})
	fmt.Println(string(out))
}
