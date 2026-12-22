package queue

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
)

type JobStatus string

const (
	StatusPending JobStatus = "pending"
	StatusRunning JobStatus = "running"
	StatusDone    JobStatus = "done"
)

type Job struct {
	ID           string    `json:"id"`
	Payload      string    `json:"payload"`
	Status       JobStatus `json:"status"`
	Owner        string    `json:"owner,omitempty"`
	LeaseUntilMs int64     `json:"lease_until_ms,omitempty"`
	Attempts     int       `json:"attempts"`
}

type State struct {
	Jobs []*Job `json:"jobs"`
}

type Store struct {
	dir string
}

func NewStore(dir string) (*Store, error) {
	if err := os.MkdirAll(filepath.Join(dir, "artifacts"), 0o755); err != nil {
		return nil, err
	}
	return &Store{dir: dir}, nil
}

func (s *Store) Dir() string {
	return s.dir
}

func (s *Store) StatePath() string {
	return filepath.Join(s.dir, "state.json")
}

func (s *Store) LedgerPath() string {
	return filepath.Join(s.dir, "ledger.ndjson")
}

func (s *Store) ArtifactPath(jobID string) string {
	return filepath.Join(s.dir, "artifacts", jobID+".json")
}

func (s *Store) LoadState() (*State, error) {
	raw, err := os.ReadFile(s.StatePath())
	if errors.Is(err, os.ErrNotExist) {
		return &State{Jobs: []*Job{}}, nil
	}
	if err != nil {
		return nil, err
	}
	var st State
	if err := json.Unmarshal(raw, &st); err != nil {
		return nil, err
	}
	if st.Jobs == nil {
		st.Jobs = []*Job{}
	}
	return &st, nil
}

func (s *Store) saveState(st *State) error {
	raw, err := json.MarshalIndent(st, "", "  ")
	if err != nil {
		return err
	}
	return os.WriteFile(s.StatePath(), raw, 0o644)
}

func (s *Store) Enqueue(id, payload string) error {
	st, err := s.LoadState()
	if err != nil {
		return err
	}
	for _, j := range st.Jobs {
		if j.ID == id {
			return nil
		}
	}
	st.Jobs = append(st.Jobs, &Job{
		ID:      id,
		Payload: payload,
		Status:  StatusPending,
	})
	return s.saveState(st)
}

// ClaimNext reserves the next available job for workerID.
func (s *Store) ClaimNext(workerID string, nowMs int64, leaseMs int64) (*Job, error) {
	st, err := s.LoadState()
	if err != nil {
		return nil, err
	}
	for _, j := range st.Jobs {
		if j.Status == StatusPending {
			j.Status = StatusRunning
			j.Owner = workerID
			j.LeaseUntilMs = nowMs + leaseMs
			j.Attempts++
			if err := s.saveState(st); err != nil {
				return nil, err
			}
			cp := *j
			return &cp, nil
		}
	}
	return nil, nil
}

func (s *Store) Complete(jobID, workerID string) error {
	st, err := s.LoadState()
	if err != nil {
		return err
	}
	for _, j := range st.Jobs {
		if j.ID == jobID {
			j.Status = StatusDone
			j.Owner = workerID
			j.LeaseUntilMs = 0
			return s.saveState(st)
		}
	}
	return os.ErrNotExist
}
