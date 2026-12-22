package worker

import (
	"encoding/json"
	"os"
	"time"

	"example.com/jobworker/internal/queue"
)

type Config struct {
	WorkerID string
	LeaseMs  int64
	JobDelay time.Duration
	NowFn    func() time.Time
}

type Artifact struct {
	JobID     string `json:"job_id"`
	Payload   string `json:"payload"`
	Processed bool   `json:"processed"`
	WorkerID  string `json:"worker_id"`
}

type SettlementEntry struct {
	JobID    string `json:"job_id"`
	Payload  string `json:"payload"`
	WorkerID string `json:"worker_id"`
}

func (c Config) nowMs() int64 {
	if c.NowFn != nil {
		return c.NowFn().UnixMilli()
	}
	return time.Now().UnixMilli()
}

func RunOnce(store *queue.Store, cfg Config) (bool, error) {
	leaseMs := cfg.LeaseMs
	if leaseMs <= 0 {
		leaseMs = 5000
	}
	job, err := store.ClaimNext(cfg.WorkerID, cfg.nowMs(), leaseMs)
	if err != nil || job == nil {
		return false, err
	}

	if cfg.JobDelay > 0 {
		time.Sleep(cfg.JobDelay)
	}

	art := Artifact{
		JobID:     job.ID,
		Payload:   job.Payload,
		Processed: true,
		WorkerID:  cfg.WorkerID,
	}
	artBytes, err := json.MarshalIndent(art, "", "  ")
	if err != nil {
		return false, err
	}
	if err := os.WriteFile(store.ArtifactPath(job.ID), artBytes, 0o644); err != nil {
		return false, err
	}

	entry := SettlementEntry{
		JobID:    job.ID,
		Payload:  job.Payload,
		WorkerID: cfg.WorkerID,
	}
	line, err := json.Marshal(entry)
	if err != nil {
		return false, err
	}
	line = append(line, '\n')

	f, err := os.OpenFile(store.LedgerPath(), os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
	if err != nil {
		return false, err
	}
	_, wErr := f.Write(line)
	cErr := f.Close()
	if wErr != nil {
		return false, wErr
	}
	if cErr != nil {
		return false, cErr
	}

	if err := store.Complete(job.ID, cfg.WorkerID); err != nil {
		return false, err
	}
	return true, nil
}

func RunUntilEmpty(store *queue.Store, cfg Config) (int, error) {
	processed := 0
	for {
		didWork, err := RunOnce(store, cfg)
		if err != nil {
			return processed, err
		}
		if !didWork {
			return processed, nil
		}
		processed++
	}
}
