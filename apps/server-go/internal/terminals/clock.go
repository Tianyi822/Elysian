package terminals

import "time"

// clock 提供可停止的定时器（确认停滞计时，11.3 起另有首帧握手计时），测试注入假钟。
type clock interface {
	NewTimer(d time.Duration) termTimer
}

// termTimer 可停止的定时器句柄。
type termTimer interface {
	C() <-chan time.Time
	Stop() bool
}

// realClock 生产时钟。
type realClock struct{}

func (realClock) NewTimer(d time.Duration) termTimer {
	return realTimer{t: time.NewTimer(d)}
}

type realTimer struct{ t *time.Timer }

func (r realTimer) C() <-chan time.Time { return r.t.C }

func (r realTimer) Stop() bool { return r.t.Stop() }
