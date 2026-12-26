package harness

import "sync"

type chatChangeSubscriber interface {
	SubscribeChatRun(runID string) (<-chan struct{}, func())
}

// chatChangeHub 独立于 Manager.mu 与 CommitNotifier，按 Run 分发流式 delta、
// 任务进度与事务提交变更通知，消除聊天 SSE 空闲时的 100ms 轮询。
type chatChangeHub struct {
	mu     sync.Mutex
	closed bool
	subs   map[string]map[chan struct{}]struct{}
}

func newChatChangeHub() *chatChangeHub {
	return &chatChangeHub{subs: make(map[string]map[chan struct{}]struct{})}
}

func (h *chatChangeHub) subscribe(runID string) (<-chan struct{}, func()) {
	ch := make(chan struct{}, 1)
	h.mu.Lock()
	if h.closed {
		h.mu.Unlock()
		close(ch)
		return ch, func() {}
	}
	if h.subs == nil {
		h.subs = make(map[string]map[chan struct{}]struct{})
	}
	set := h.subs[runID]
	if set == nil {
		set = make(map[chan struct{}]struct{})
		h.subs[runID] = set
	}
	set[ch] = struct{}{}
	h.mu.Unlock()

	var once sync.Once
	return ch, func() {
		once.Do(func() {
			h.mu.Lock()
			if set := h.subs[runID]; set != nil {
				delete(set, ch)
				if len(set) == 0 {
					delete(h.subs, runID)
				}
			}
			h.mu.Unlock()
		})
	}
}

func (h *chatChangeHub) notifyRun(runID string) {
	if h == nil || runID == "" {
		return
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	if h.closed {
		return
	}
	for ch := range h.subs[runID] {
		select {
		case ch <- struct{}{}:
		default:
		}
	}
}

func (h *chatChangeHub) notifyAll() {
	if h == nil {
		return
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	if h.closed || len(h.subs) == 0 {
		return
	}
	for _, set := range h.subs {
		for ch := range set {
			select {
			case ch <- struct{}{}:
			default:
			}
		}
	}
}

func (h *chatChangeHub) close() {
	if h == nil {
		return
	}
	h.mu.Lock()
	if h.closed {
		h.mu.Unlock()
		return
	}
	h.closed = true
	for runID, set := range h.subs {
		for ch := range set {
			select {
			case ch <- struct{}{}:
			default:
			}
		}
		delete(h.subs, runID)
	}
	h.mu.Unlock()
}
