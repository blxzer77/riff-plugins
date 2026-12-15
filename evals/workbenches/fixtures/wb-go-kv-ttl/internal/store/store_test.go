package store

import (
	"path/filepath"
	"testing"
)

func TestPutAndGetPersist(t *testing.T) {
	p := filepath.Join(t.TempDir(), "kv.json")
	s, err := Open(p)
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	if err := s.Put("hello", "world"); err != nil {
		t.Fatalf("put: %v", err)
	}
	s2, err := Open(p)
	if err != nil {
		t.Fatalf("reopen: %v", err)
	}
	got, err := s2.Get("hello")
	if err != nil || got != "world" {
		t.Fatalf("got (%q, %v), want (\"world\", nil)", got, err)
	}
}
