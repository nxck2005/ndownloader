package download

// Chunk is a half-open-free byte range: both Start and End are inclusive, which
// matches the HTTP Range header's own convention.
type Chunk struct {
	Index int
	Start int64
	End   int64
}

func (c Chunk) Len() int64 { return c.End - c.Start + 1 }

// planChunks divides size into fixed-width chunks. Workers pull from a shared
// queue of these rather than owning one large static range each, so a fast
// worker simply takes more work and the download does not finish at the pace of
// the slowest connection.
func planChunks(size, chunkSize int64) []Chunk {
	if size <= 0 || chunkSize <= 0 {
		return nil
	}
	n := (size + chunkSize - 1) / chunkSize
	chunks := make([]Chunk, 0, n)
	for i := int64(0); i < n; i++ {
		start := i * chunkSize
		end := start + chunkSize - 1
		if end >= size {
			end = size - 1
		}
		chunks = append(chunks, Chunk{Index: int(i), Start: start, End: end})
	}
	return chunks
}
