package cron

import (
	"bytes"
	"strings"
	"sync"
	"testing"
)

func TestRedactLimitWriterSplitAcrossChunks(t *testing.T) {
	const secret = "sk-live-secret-9988"
	input := "prefix " + secret + " middle " + secret + " suffix\n"

	for _, chunkSize := range []int{1, 2, 3, 4, 5, 7, 13, len(secret) - 1, len(secret), len(input)} {
		var dst bytes.Buffer
		w := NewRedactLimitWriter(&dst, []string{secret, secret}, 1024)

		for i := 0; i < len(input); i += chunkSize {
			end := i + chunkSize
			if end > len(input) {
				end = len(input)
			}
			n, err := w.Write([]byte(input[i:end]))
			if err != nil {
				t.Fatalf("chunkSize=%d Write failed: %v", chunkSize, err)
			}
			if n != end-i {
				t.Fatalf("chunkSize=%d Write returned %d, want %d", chunkSize, n, end-i)
			}
		}
		if err := w.Flush(); err != nil {
			t.Fatalf("chunkSize=%d Flush failed: %v", chunkSize, err)
		}

		got := dst.String()
		want := "prefix *** middle *** suffix\n"
		if got != want {
			t.Fatalf("chunkSize=%d got %q, want %q", chunkSize, got, want)
		}
		if strings.Contains(got, secret) || strings.Contains(got, "sk-live") || strings.Contains(got, "9988") {
			t.Fatalf("chunkSize=%d leaked secret fragment in %q", chunkSize, got)
		}
		if w.Truncated() {
			t.Fatalf("chunkSize=%d unexpectedly truncated", chunkSize)
		}
		if w.WrittenBytes() != int64(len(want)) {
			t.Fatalf("chunkSize=%d WrittenBytes=%d, want %d", chunkSize, w.WrittenBytes(), len(want))
		}
	}
}

func TestRedactLimitWriterPrefersLongestOverlappingSecret(t *testing.T) {
	secrets := []string{"abcd", "abcd-efgh-1234", "sk-tok"}
	input := "A=abcd-efgh-1234 B=abcd C=sk-tok\n"

	var dst bytes.Buffer
	w := NewRedactLimitWriter(&dst, secrets, 1024)
	for i := 0; i < len(input); i += 3 {
		end := min(i+3, len(input))
		if _, err := w.Write([]byte(input[i:end])); err != nil {
			t.Fatalf("Write failed: %v", err)
		}
	}
	if err := w.Flush(); err != nil {
		t.Fatalf("Flush failed: %v", err)
	}
	want := "A=*** B=*** C=***\n"
	if got := dst.String(); got != want {
		t.Fatalf("got %q, want %q", got, want)
	}
	if strings.Contains(dst.String(), "efgh") || strings.Contains(dst.String(), "1234") {
		t.Fatalf("leaked suffix of longer secret: %q", dst.String())
	}
}

func TestRedactLimitWriterIgnoresShortSecrets(t *testing.T) {
	var dst bytes.Buffer
	w := NewRedactLimitWriter(&dst, []string{"", "1", "ok", "abc", "real-secret"}, 1024)

	input := "step 1 ok abc real-secret done"
	for i := 0; i < len(input); i += 2 {
		end := min(i+2, len(input))
		if _, err := w.Write([]byte(input[i:end])); err != nil {
			t.Fatalf("Write failed: %v", err)
		}
	}
	if err := w.Flush(); err != nil {
		t.Fatalf("Flush failed: %v", err)
	}

	want := "step 1 ok abc *** done"
	if got := dst.String(); got != want {
		t.Fatalf("got %q, want %q", got, want)
	}
}

func TestRedactLimitWriterTruncationSwallowsWithoutError(t *testing.T) {
	var dst bytes.Buffer
	const maxBytes int64 = 64
	w := NewRedactLimitWriter(&dst, []string{"sk-live-secret-9988"}, maxBytes)

	chunk := []byte("0123456789sk-live-secret-9988-abcdef")
	for i := 0; i < 10; i++ {
		n, err := w.Write(chunk)
		if err != nil {
			t.Fatalf("iter %d Write returned error after truncation: %v", i, err)
		}
		if n != len(chunk) {
			t.Fatalf("iter %d Write returned n=%d, want %d", i, n, len(chunk))
		}
	}
	if err := w.Flush(); err != nil {
		t.Fatalf("Flush failed: %v", err)
	}

	if !w.Truncated() {
		t.Fatal("expected Truncated() == true")
	}
	if int64(dst.Len()) != maxBytes {
		t.Fatalf("dst.Len()=%d, want %d", dst.Len(), maxBytes)
	}
	if w.WrittenBytes() != maxBytes {
		t.Fatalf("WrittenBytes()=%d, want %d", w.WrittenBytes(), maxBytes)
	}
	if strings.Contains(dst.String(), "sk-live") || strings.Contains(dst.String(), "secret-9988") {
		t.Fatalf("leaked secret across truncation boundary: %q", dst.String())
	}
}

func TestRedactLimitWriterExactFitIsNotTruncated(t *testing.T) {
	var dst bytes.Buffer
	payload := strings.Repeat("a", 64)
	w := NewRedactLimitWriter(&dst, []string{"sk-live-secret-9988"}, 64)
	if _, err := w.Write([]byte(payload)); err != nil {
		t.Fatalf("Write failed: %v", err)
	}
	if err := w.Flush(); err != nil {
		t.Fatalf("Flush failed: %v", err)
	}
	if w.Truncated() {
		t.Fatal("expected Truncated() == false when output matches maxBytes exactly")
	}
	if w.WrittenBytes() != 64 || dst.String() != payload {
		t.Fatalf("unexpected output len=%d written=%d", dst.Len(), w.WrittenBytes())
	}
}

func TestRedactLimitWriterTruncationOnFlushBoundary(t *testing.T) {
	var dst bytes.Buffer
	w := NewRedactLimitWriter(&dst, []string{"abcdefghij"}, 8)
	input := "123456789" // len=9, tailKeep=9, nothing emitted until Flush
	if _, err := w.Write([]byte(input)); err != nil {
		t.Fatalf("Write failed: %v", err)
	}
	if w.Truncated() {
		t.Fatal("should not truncate before Flush emits tail")
	}
	if err := w.Flush(); err != nil {
		t.Fatalf("Flush failed: %v", err)
	}
	if !w.Truncated() || dst.String() != "12345678" || w.WrittenBytes() != 8 {
		t.Fatalf("Flush truncation mismatch: truncated=%v dst=%q written=%d", w.Truncated(), dst.String(), w.WrittenBytes())
	}
}

func TestRedactLimitWriterConcurrentWrites(t *testing.T) {
	var dst bytes.Buffer
	w := NewRedactLimitWriter(&dst, []string{"super-secret-token"}, 1<<20)

	var wg sync.WaitGroup
	for i := 0; i < 8; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for j := 0; j < 200; j++ {
				if _, err := w.Write([]byte("line super-secret-token ok\n")); err != nil {
					t.Errorf("Write failed: %v", err)
					return
				}
			}
		}()
	}
	wg.Wait()
	if err := w.Flush(); err != nil {
		t.Fatalf("Flush failed: %v", err)
	}
	if strings.Contains(dst.String(), "super-secret-token") {
		t.Fatal("concurrent write leaked secret")
	}
	if w.WrittenBytes() != int64(dst.Len()) {
		t.Fatalf("WrittenBytes=%d != dst.Len=%d", w.WrittenBytes(), dst.Len())
	}
}
