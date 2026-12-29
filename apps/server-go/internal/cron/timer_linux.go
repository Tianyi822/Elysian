package cron

import (
	"errors"
	"os"
	"time"

	"golang.org/x/sys/unix"
)

// 使用绝对墙钟，到点或系统改钟都会唤醒调度器。非阻塞 fd 交给 Go 的网络轮询器，
// 关闭文件即可解除 Read，退出时先等待唯一的读取协程。
type wallTimer struct {
	file *os.File
	tick chan time.Time
	done chan struct{}
}

func newWallTimer() (*wallTimer, error) {
	fd, err := unix.TimerfdCreate(unix.CLOCK_REALTIME, unix.TFD_CLOEXEC|unix.TFD_NONBLOCK)
	if err != nil {
		return nil, err
	}
	t := &wallTimer{file: os.NewFile(uintptr(fd), "cron-timer"), tick: make(chan time.Time, 1), done: make(chan struct{})}
	go func() {
		defer close(t.done)
		defer close(t.tick)
		var buf [8]byte
		for {
			_, err := t.file.Read(buf[:])
			if errors.Is(err, unix.EINTR) {
				continue
			}
			if err != nil && !errors.Is(err, unix.ECANCELED) {
				return
			}
			select {
			case t.tick <- time.Now():
			default:
			}
		}
	}()
	return t, nil
}

func (t *wallTimer) arm(at time.Time) error {
	spec := unix.ItimerSpec{Value: unix.NsecToTimespec(at.UnixNano())}
	err := unix.TimerfdSettime(int(t.file.Fd()), unix.TFD_TIMER_ABSTIME|unix.TFD_TIMER_CANCEL_ON_SET, &spec, nil)
	// 改钟和重新设定同时发生时，旧计时取消但新截止时刻已生效。
	if errors.Is(err, unix.ECANCELED) {
		return nil
	}
	return err
}

func (t *wallTimer) close() {
	_ = t.file.Close()
	<-t.done
}
