package terminals

// replayRing 是每条会话的原始输出环形缓冲：固定 TERMINAL_REPLAY_BYTES 容量，会话创建时
// 一次分配，容量是 TERMINAL_REPLAY_BLOCK_BYTES 的整数倍。只记两个绝对偏移：base 是最旧
// 保留字节（恒为块边界），end 是下一个写入位置（即累计写入量）。淘汰以整块进行，保留量
// 恒不超过容量，发生过淘汰之后落在 (容量−块, 容量] 内。缓冲里只存原始字节，不改写、
// 不剥离、不重排。
//
// 淘汰在拷入新数据之前完成：被淘汰的块经 onEvict 交给滞后跟踪器时仍是原始字节，没有被
// 回绕写入改写；写入完成后的状态与「写入后超量即淘汰」完全相同。onEvict 收到的是缓冲内
// 的切片，只在回调期间有效。
//
// replayRing 自身不加锁，由调用方持有会话锁。
type replayRing struct {
	buf     []byte
	base    int64
	end     int64
	onEvict func([]byte)
}

func newReplayRing(onEvict func([]byte)) *replayRing {
	return &replayRing{buf: make([]byte, TERMINAL_REPLAY_BYTES), onEvict: onEvict}
}

// write 追加一段原始输出；p 在返回后即可复用。
func (r *replayRing) write(p []byte) {
	if len(p) > len(r.buf) {
		// 单次写入超过容量（输出泵的读块不超过 32 KiB，不会走到这里）：按块拆开，
		// 让每一步都满足不变量。
		for len(p) > 0 {
			n := min(len(p), TERMINAL_REPLAY_BLOCK_BYTES)
			r.write(p[:n])
			p = p[n:]
		}
		return
	}
	for r.base < r.end && r.end-r.base+int64(len(p)) > int64(len(r.buf)) {
		r.evictOldest()
	}
	first := copy(r.buf[int(r.end%int64(len(r.buf))):], p)
	if first < len(p) {
		copy(r.buf, p[first:])
	}
	r.end += int64(len(p))
}

// evictOldest 丢掉最旧的一个块。被淘汰的块总是落在已写入的数据内：会触发淘汰的写入
// 之前，保留量已远大于一个块。
func (r *replayRing) evictOldest() {
	pos := int(r.base % int64(len(r.buf)))
	if r.onEvict != nil {
		r.onEvict(r.buf[pos : pos+TERMINAL_REPLAY_BLOCK_BYTES])
	}
	r.base += TERMINAL_REPLAY_BLOCK_BYTES
}

// snapshot 从绝对偏移 from 起拷出至多 max 字节到独立切片。from 早于 base（已淘汰）或
// 晚于 end 时 ok 为 false；max 不大于 0 时返回空切片且 ok 为 true。
func (r *replayRing) snapshot(from int64, max int) ([]byte, bool) {
	if from < r.base || from > r.end {
		return nil, false
	}
	n := min(int64(max), r.end-from)
	if n <= 0 {
		return nil, true
	}
	out := make([]byte, n)
	first := copy(out, r.buf[int(from%int64(len(r.buf))):])
	copy(out[first:], r.buf)
	return out, true
}
