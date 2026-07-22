package download

import (
	"encoding/json"
	"os"
	"path/filepath"
	"sort"
	"sync"
)

const stateSuffix = ".ndl"

func statePath(target string) string { return target + stateSuffix }

// state is the sidecar resume record. It is written atomically and holds only
// chunks that were fully verified, so a torn or stale record can never cause a
// partially-written chunk to be treated as complete.
type state struct {
	URL       string `json:"url"`
	Size      int64  `json:"size"`
	Validator string `json:"validator"`
	ChunkSize int64  `json:"chunk_size"`
	Completed []int  `json:"completed"`

	path  string
	mu    sync.Mutex
	set   map[int]bool
	dirty bool
}

func newState(path string, t *Target, chunkSize int64) *state {
	return &state{
		URL:       t.URL,
		Size:      t.Size,
		Validator: t.Validator,
		ChunkSize: chunkSize,
		path:      statePath(path),
		set:       make(map[int]bool),
		// Dirty from birth: the sidecar must be written before any bytes land,
		// so that a preallocated file is always identifiable as an unfinished
		// download rather than a complete one.
		dirty: true,
	}
}

// loadState returns a resumable state, or nil when none applies. Any mismatch
// in URL, size, chunk size, or validator means the remote file may have changed
// underneath us, so the old progress is discarded rather than trusted.
func loadState(path string, t *Target, chunkSize int64) *state {
	raw, err := os.ReadFile(statePath(path))
	if err != nil {
		return nil
	}
	var s state
	if json.Unmarshal(raw, &s) != nil {
		return nil
	}
	if s.URL != t.URL || s.Size != t.Size || s.ChunkSize != chunkSize || s.Validator != t.Validator {
		return nil
	}
	if _, err := os.Stat(path); err != nil {
		return nil // the partial file is gone; the record is meaningless
	}

	s.path = statePath(path)
	s.set = make(map[int]bool, len(s.Completed))
	for _, i := range s.Completed {
		s.set[i] = true
	}
	return &s
}

func (s *state) complete(index int) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if !s.set[index] {
		s.set[index] = true
		s.dirty = true
	}
}

func (s *state) isComplete(index int) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.set[index]
}

func (s *state) completedBytes(chunks []Chunk) int64 {
	s.mu.Lock()
	defer s.mu.Unlock()
	var n int64
	for _, c := range chunks {
		if s.set[c.Index] {
			n += c.Len()
		}
	}
	return n
}

// save writes via a temp file and rename so a crash mid-write cannot leave a
// truncated record behind.
func (s *state) save() error {
	s.mu.Lock()
	if !s.dirty {
		s.mu.Unlock()
		return nil
	}
	s.Completed = make([]int, 0, len(s.set))
	for i := range s.set {
		s.Completed = append(s.Completed, i)
	}
	sort.Ints(s.Completed)
	s.dirty = false
	raw, err := json.Marshal(s)
	s.mu.Unlock()

	if err != nil {
		return err
	}

	tmp, err := os.CreateTemp(filepath.Dir(s.path), filepath.Base(s.path)+".*")
	if err != nil {
		return err
	}
	defer os.Remove(tmp.Name())

	if _, err := tmp.Write(raw); err != nil {
		tmp.Close()
		return err
	}
	if err := tmp.Sync(); err != nil {
		tmp.Close()
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	return os.Rename(tmp.Name(), s.path)
}

func (s *state) remove() { os.Remove(s.path) }
