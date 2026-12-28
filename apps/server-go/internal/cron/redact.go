package cron

import (
	"bytes"
	"io"
	"sort"
	"sync"
)

var redactionMask = []byte("***")

const minSecretRedactLen = 4

// RedactLimitWriter 在写入下游前对长度 >= 4 字节的敏感值执行跨块流式脱敏（替换为 ***），
// 并在达到 maxBytes 后静默吞掉后续输出（不返回错误）以免子进程因 EPIPE 异常提前退出。
// 该类型并发安全，可供 stdout 与 stderr 共享。
type RedactLimitWriter struct {
	mu        sync.Mutex
	dst       io.Writer
	maxBytes  int64
	written   int64
	truncated bool

	byFirst [256][][]byte
	maxLen  int
	pending []byte
}

// NewRedactLimitWriter 构造流式脱敏与容量限额写入器。
// 长度小于 4 字节的秘密将被忽略；maxBytes <= 0 表示不限制输出字节数。
func NewRedactLimitWriter(dst io.Writer, secrets []string, maxBytes int64) *RedactLimitWriter {
	w := &RedactLimitWriter{
		dst:      dst,
		maxBytes: maxBytes,
	}

	seen := make(map[string]struct{}, len(secrets))
	filtered := make([]string, 0, len(secrets))
	for _, s := range secrets {
		if len(s) < minSecretRedactLen {
			continue
		}
		if _, dup := seen[s]; dup {
			continue
		}
		seen[s] = struct{}{}
		filtered = append(filtered, s)
		if len(s) > w.maxLen {
			w.maxLen = len(s)
		}
	}

	// 按长度降序排序，确保同一位置优先匹配最长秘密，避免部分掩码泄露尾部。
	sort.Slice(filtered, func(i, j int) bool {
		if len(filtered[i]) != len(filtered[j]) {
			return len(filtered[i]) > len(filtered[j])
		}
		return filtered[i] < filtered[j]
	})

	for _, s := range filtered {
		b := []byte(s)
		w.byFirst[b[0]] = append(w.byFirst[b[0]], b)
	}
	return w
}

// Write 将 p 纳入滑动窗口并对安全前缀执行脱敏后写入下游。
// 达到 maxBytes 上限后始终返回 len(p), nil。
func (w *RedactLimitWriter) Write(p []byte) (int, error) {
	if len(p) == 0 {
		return 0, nil
	}
	w.mu.Lock()
	defer w.mu.Unlock()

	if w.truncated {
		return len(p), nil
	}
	if w.maxLen == 0 {
		if err := w.writeLimited(p); err != nil {
			return 0, err
		}
		return len(p), nil
	}

	w.pending = append(w.pending, p...)
	if err := w.drainLocked(false); err != nil {
		return 0, err
	}
	return len(p), nil
}

// Flush 在输入流结束后刷出滑动缓冲中剩余字节（仍执行脱敏与上限截断）。
func (w *RedactLimitWriter) Flush() error {
	w.mu.Lock()
	defer w.mu.Unlock()

	if w.truncated || len(w.pending) == 0 {
		w.pending = nil
		return nil
	}
	return w.drainLocked(true)
}

// WrittenBytes 返回已实际写入下游的字节总数。
func (w *RedactLimitWriter) WrittenBytes() int64 {
	w.mu.Lock()
	defer w.mu.Unlock()
	return w.written
}

// Truncated 返回是否因超出 maxBytes 上限丢弃过输出字节。
func (w *RedactLimitWriter) Truncated() bool {
	w.mu.Lock()
	defer w.mu.Unlock()
	return w.truncated
}

func (w *RedactLimitWriter) drainLocked(eof bool) error {
	buf := w.pending
	unflushed := 0
	i := 0
	for i < len(buf) {
		if !eof && i+w.maxLen > len(buf) {
			break
		}
		if matchLen := w.matchAt(buf[i:]); matchLen > 0 {
			if i > unflushed {
				if err := w.writeLimited(buf[unflushed:i]); err != nil {
					return err
				}
				if w.truncated {
					w.pending = nil
					return nil
				}
			}
			if err := w.writeLimited(redactionMask); err != nil {
				return err
			}
			if w.truncated {
				w.pending = nil
				return nil
			}
			i += matchLen
			unflushed = i
			continue
		}
		i++
	}

	if i > unflushed {
		if err := w.writeLimited(buf[unflushed:i]); err != nil {
			return err
		}
		if w.truncated {
			w.pending = nil
			return nil
		}
	}

	if eof || i >= len(buf) {
		w.pending = nil
		return nil
	}
	remaining := len(buf) - i
	copy(w.pending[:remaining], buf[i:])
	w.pending = w.pending[:remaining]
	return nil
}

func (w *RedactLimitWriter) matchAt(slice []byte) int {
	candidates := w.byFirst[slice[0]]
	for _, secret := range candidates {
		if bytes.HasPrefix(slice, secret) {
			return len(secret)
		}
	}
	return 0
}

func (w *RedactLimitWriter) writeLimited(data []byte) error {
	if len(data) == 0 || w.truncated {
		return nil
	}
	toWrite := data
	hitLimit := false
	if w.maxBytes > 0 {
		remaining := w.maxBytes - w.written
		if remaining <= 0 {
			w.truncated = true
			return nil
		}
		if int64(len(toWrite)) > remaining {
			toWrite = toWrite[:remaining]
			hitLimit = true
		}
	}

	n, err := w.dst.Write(toWrite)
	w.written += int64(n)
	if err != nil {
		return err
	}
	if hitLimit {
		w.truncated = true
	}
	return nil
}
