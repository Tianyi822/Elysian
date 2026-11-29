package terminals

import (
	"bytes"
	"math/rand/v2"
	"testing"
)

// evictRecorder 记录环形缓冲交出的淘汰块：滞后跟踪器只应按整块、按顺序、各一次地
// 收到被淘汰的原始字节。
type evictRecorder struct {
	sizes []int
	data  []byte
}

func (e *evictRecorder) onEvict(block []byte) {
	e.sizes = append(e.sizes, len(block))
	e.data = append(e.data, block...)
}

// ringStream 生成确定性伪随机输出流（固定种子，测试可复现）。
func ringStream(n int, seed uint64) []byte {
	rng := rand.New(rand.NewPCG(seed, seed+1))
	out := make([]byte, n)
	for i := range out {
		out[i] = byte(rng.Uint64())
	}
	return out
}

// assertRingInvariants 核对规格 5.1 的全部不变量：end 为累计写入量、base 恒为块边界、
// 保留量不超过容量且淘汰后落在 (容量−块, 容量] 内、从 base 读出的字节与原流逐字节相同。
func assertRingInvariants(t *testing.T, ring *replayRing, stream []byte) {
	t.Helper()
	capBytes := len(ring.buf)
	if capBytes != TERMINAL_REPLAY_BYTES {
		t.Fatalf("缓冲容量 %d 不等于 TERMINAL_REPLAY_BYTES %d", capBytes, TERMINAL_REPLAY_BYTES)
	}
	if ring.end != int64(len(stream)) {
		t.Fatalf("end=%d，应为累计写入量 %d", ring.end, len(stream))
	}
	if ring.base < 0 || ring.base > ring.end || ring.base%TERMINAL_REPLAY_BLOCK_BYTES != 0 {
		t.Fatalf("base=%d 不是块边界或越界（end=%d，块=%d）", ring.base, ring.end, TERMINAL_REPLAY_BLOCK_BYTES)
	}
	retained := ring.end - ring.base
	if retained > int64(capBytes) {
		t.Fatalf("保留量 %d 超过容量 %d", retained, capBytes)
	}
	if ring.base > 0 && retained <= int64(capBytes-TERMINAL_REPLAY_BLOCK_BYTES) {
		t.Fatalf("已淘汰后的保留量 %d 不在 (%d, %d] 内", retained, capBytes-TERMINAL_REPLAY_BLOCK_BYTES, capBytes)
	}
	got, ok := ring.snapshot(ring.base, capBytes+1)
	if !ok || !bytes.Equal(got, stream[ring.base:]) {
		t.Fatalf("从 base 起读出的字节与原流不一致：ok=%v len=%d want=%d", ok, len(got), len(stream)-int(ring.base))
	}
}

func TestRingWrapAroundAndEviction(t *testing.T) {
	if TERMINAL_REPLAY_BYTES != 512*1024 || TERMINAL_REPLAY_BLOCK_BYTES != 16*1024 || TERMINAL_REPLAY_BYTES%TERMINAL_REPLAY_BLOCK_BYTES != 0 {
		t.Fatalf("重放缓冲常量不符规格：容量 %d 块 %d", TERMINAL_REPLAY_BYTES, TERMINAL_REPLAY_BLOCK_BYTES)
	}
	block, capBytes := TERMINAL_REPLAY_BLOCK_BYTES, TERMINAL_REPLAY_BYTES

	t.Run("未超过容量时不淘汰，全部字节可从 0 读出", func(t *testing.T) {
		var evicted evictRecorder
		ring := newReplayRing(evicted.onEvict)
		stream := ringStream(capBytes, 1)
		ring.write(stream[:capBytes-block])
		ring.write(stream[capBytes-block:])
		assertRingInvariants(t, ring, stream)
		if ring.base != 0 || len(evicted.sizes) != 0 {
			t.Fatalf("未超过容量却发生淘汰：base=%d evictions=%v", ring.base, evicted.sizes)
		}
		got, ok := ring.snapshot(0, capBytes)
		if !ok || !bytes.Equal(got, stream) {
			t.Fatalf("满容量读取不一致：ok=%v len=%d", ok, len(got))
		}
	})

	t.Run("超过容量后按整块淘汰，跨物理回绕读取正确", func(t *testing.T) {
		total := 3*capBytes + 2*block + 777 // 物理上回绕三次以上，末端不对齐块
		stream := ringStream(total, 2)
		var evicted evictRecorder
		ring := newReplayRing(evicted.onEvict)
		// 写入块大小不一：含 1 字节、跨块的 32 KiB 读块与整块，不改变淘汰粒度。
		sizes := []int{1, 17, TERMINAL_DATA_MAX_BYTES, block, 4096, 5, 3 * block, 701}
		written := 0
		for i := 0; written < total; i++ {
			n := min(sizes[i%len(sizes)], total-written)
			ring.write(stream[written : written+n])
			written += n
			assertRingInvariants(t, ring, stream[:written])
		}
		wantBase := int64((total - capBytes + block - 1) / block * block)
		if ring.base != wantBase {
			t.Fatalf("base=%d，应为按块向上取整的 %d", ring.base, wantBase)
		}
		// 淘汰的是最旧的整块：每块长度恒为块大小，拼接起来恰为原流在 base 之前的前缀。
		// 若淘汰发生在新数据覆盖之后，这里读到的就是被改写过的字节。
		if !bytes.Equal(evicted.data, stream[:wantBase]) {
			t.Fatalf("淘汰的字节与原流前缀不一致：got %d bytes，want %d bytes", len(evicted.data), wantBase)
		}
		if len(evicted.sizes) != int(wantBase/int64(block)) {
			t.Fatalf("淘汰次数 %d，应为 %d", len(evicted.sizes), wantBase/int64(block))
		}
		for i, size := range evicted.sizes {
			if size != block {
				t.Fatalf("第 %d 次淘汰 %d 字节，不是整块 %d", i, size, block)
			}
		}
		got, ok := ring.snapshot(ring.base, capBytes)
		if !ok || !bytes.Equal(got, stream[wantBase:]) {
			t.Fatalf("回绕读取不一致：ok=%v len=%d want=%d", ok, len(got), int(total)-int(wantBase))
		}
	})
}

func TestRingSnapshotAtBaseAndBeyond(t *testing.T) {
	block, capBytes := TERMINAL_REPLAY_BLOCK_BYTES, TERMINAL_REPLAY_BYTES
	stream := ringStream(capBytes+5*block+1, 3)
	ring := newReplayRing(nil)
	ring.write(stream[:block+9])

	// 尚未淘汰：从 0 起可读，末端处为空，越过末端被拒。
	got, ok := ring.snapshot(0, 10)
	if !ok || !bytes.Equal(got, stream[:10]) {
		t.Fatalf("未淘汰时从 0 读取失败：ok=%v %q", ok, got)
	}
	if got, ok = ring.snapshot(ring.end, 10); !ok || len(got) != 0 {
		t.Fatalf("流末端应返回空且 ok：ok=%v len=%d", ok, len(got))
	}
	if _, ok = ring.snapshot(ring.end+1, 10); ok {
		t.Fatal("越过流末端仍返回 ok")
	}

	ring.write(stream[block+9:])
	assertRingInvariants(t, ring, stream)
	base := ring.base
	if base == 0 || base > int64(capBytes-64) {
		t.Fatalf("测试样本应已淘汰且 base 远离物理回绕点：base=%d", base)
	}

	// 从 base 起一次读到末端；上限超过剩余量时按剩余量截断。
	got, ok = ring.snapshot(base, capBytes+1)
	if !ok || !bytes.Equal(got, stream[base:]) {
		t.Fatalf("从 base 读取不一致：ok=%v len=%d want=%d", ok, len(got), len(stream)-int(base))
	}

	// 物理回绕点（绝对偏移为容量整数倍处）两侧：两段拷贝拼接后仍与原流一致。
	for _, off := range []int64{int64(capBytes) - 7, int64(capBytes) - 1, int64(capBytes), int64(capBytes) + 1} {
		got, ok = ring.snapshot(off, 64)
		if !ok || !bytes.Equal(got, stream[off:off+64]) {
			t.Fatalf("物理回绕点 %d 处读取不一致：ok=%v", off, ok)
		}
	}
	// 起点落在块内任意位置都按绝对偏移读取。
	got, ok = ring.snapshot(base+int64(block)+3, 1000)
	if !ok || !bytes.Equal(got, stream[base+int64(block)+3:base+int64(block)+1003]) {
		t.Fatalf("块内偏移读取不一致：ok=%v", ok)
	}

	// 上限为 0 或负数：空且 ok。
	for _, max := range []int{0, -1} {
		if got, ok = ring.snapshot(base, max); !ok || len(got) != 0 {
			t.Fatalf("max=%d 应返回空且 ok：ok=%v len=%d", max, ok, len(got))
		}
	}

	// 已淘汰的起点与越过末端的起点一律被拒。
	for _, from := range []int64{0, base - 1, ring.end + 1, ring.end + int64(block)} {
		if _, ok = ring.snapshot(from, 8); ok {
			t.Fatalf("起点 %d 不可读却返回 ok（base=%d end=%d）", from, base, ring.end)
		}
	}

	// 快照是独立切片：改写它不影响缓冲，之后的写入也不改动已取出的内容。
	snap, _ := ring.snapshot(base, 64)
	keep := append([]byte(nil), snap...)
	for i := range snap {
		snap[i] ^= 0xff
	}
	if again, _ := ring.snapshot(base, 64); !bytes.Equal(again, stream[base:base+64]) {
		t.Fatal("改写快照影响了缓冲内容")
	}
	ring.write(ringStream(block, 4))
	if !bytes.Equal(keep, stream[base:base+64]) {
		t.Fatal("后续写入改动了已取出的快照")
	}
}

func TestRingNeverExceedsCap(t *testing.T) {
	block, capBytes := TERMINAL_REPLAY_BLOCK_BYTES, TERMINAL_REPLAY_BYTES
	rng := rand.New(rand.NewPCG(7, 42))
	var evicted evictRecorder
	ring := newReplayRing(evicted.onEvict)
	var stream []byte
	for i := 0; i < 300; i++ {
		var n int
		if i%9 == 0 {
			n = 2*capBytes + rng.IntN(4096) // 单次写入超过容量：现实中的读块不会，缓冲仍须自洽
		} else {
			n = 1 + rng.IntN(50000)
		}
		chunk := ringStream(n, rng.Uint64())
		stream = append(stream, chunk...)
		ring.write(chunk)
		assertRingInvariants(t, ring, stream)
		if !bytes.Equal(evicted.data, stream[:ring.base]) {
			t.Fatalf("第 %d 次写入后淘汰字节与原流前缀不一致", i)
		}
		for i, size := range evicted.sizes {
			if size != block {
				t.Fatalf("第 %d 次淘汰 %d 字节，不是整块", i, size)
			}
		}
	}
}
