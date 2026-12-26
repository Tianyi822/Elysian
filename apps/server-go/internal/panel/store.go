package panel

import (
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"sort"
	"sync"
	"syscall"
	"time"

	"elysian/server/internal/agent/harness/sessionstore"
	"elysian/server/internal/config"
	"elysian/server/internal/shared"
	"elysian/server/internal/tasklog"
	"elysian/server/internal/taskstore"
)

var idPattern = regexp.MustCompile(`^[a-f0-9]{32}$`)
var requestPattern = regexp.MustCompile(`^[a-zA-Z0-9-]{8,80}$`)
var commitPattern = regexp.MustCompile(`^(?:[a-f0-9]{40}|[a-f0-9]{64})$`)

// buildTagPattern 命名 CI 为固定提交发布的 build-<完整SHA> 预发布标签。
var buildTagPattern = regexp.MustCompile(`^build-[a-f0-9]{40}$`)

type Store struct {
	Root      string
	Inspector sessionstore.Inspector
}

func (s Store) updateCheckPath(channel UpdateChannel, source UpdateSource) string {
	source = normalizeSource(source)
	name := "panel-update-check-" + string(source) + "-" + string(normalizeChannel(channel)) + ".json"
	return filepath.Join(s.Root, "state", name)
}

func (s Store) releaseCachePath(source UpdateSource) string {
	return filepath.Join(s.Root, "state", "panel-update-releases-"+string(normalizeSource(source))+".json")
}

// 互斥等待上限：独占等待（维护提交）25 秒——低于前端 30 秒中止，「面板正忙」能回到
// 浏览器而不是让用户只看到连接超时；共享等待（普通写请求）90 秒——只需覆盖一次维护
// 提交或安装脚本的独占持有。并发长写（如上传全程持共享锁）不再把提交无限期挂起。
var (
	exclusiveGateWait = 25 * time.Second
	sharedGateWait    = 90 * time.Second
)

// 请求写操作持共享锁，维护提交持独占锁，等待已经开始的写请求结束；等待按上面的
// 上限及时以中文错误拒绝，由前端提示稍后重试。
func (s Store) mutationGate(sharedLock bool, fn func() error) error {
	if err := os.MkdirAll(s.tasksDir(), 0700); err != nil {
		return err
	}
	f, err := os.OpenFile(filepath.Join(s.tasksDir(), "operations.lock"), os.O_CREATE|os.O_RDWR, 0600)
	if err != nil {
		return err
	}
	defer f.Close()
	mode := syscall.LOCK_EX
	wait := exclusiveGateWait
	busy := shared.Unavailable("面板正忙，请稍后重试")
	if sharedLock {
		mode = syscall.LOCK_SH
		wait = sharedGateWait
		busy = shared.Conflict("面板正在维护，暂不能修改配置或执行部署，请稍后重试")
	}
	deadline := time.Now().Add(wait)
	for {
		err = syscall.Flock(int(f.Fd()), mode|syscall.LOCK_NB)
		if err == nil {
			break
		}
		if err == syscall.EINTR {
			continue
		}
		if err != syscall.EWOULDBLOCK || time.Now().After(deadline) {
			return busy
		}
		time.Sleep(20 * time.Millisecond)
	}
	defer syscall.Flock(int(f.Fd()), syscall.LOCK_UN)
	return fn()
}

func (s Store) tasksDir() string          { return filepath.Join(s.Root, "state", "panel-maintenance") }
func (s Store) networkPath() string       { return filepath.Join(s.Root, "config", "panel-network.json") }
func (s Store) taskPath(id string) string { return s.ledger().Path(id) }
func (s Store) logPath(id string) string  { return filepath.Join(s.tasksDir(), id+".log") }

func (s Store) ledger() taskstore.Dir { return taskstore.Dir(s.tasksDir()) }

func (s Store) tryWorkerLock() (*os.File, error) {
	if err := os.MkdirAll(s.tasksDir(), 0700); err != nil {
		return nil, err
	}
	f, err := os.OpenFile(filepath.Join(s.tasksDir(), "worker.lock"), os.O_CREATE|os.O_RDWR, 0600)
	if err != nil {
		return nil, err
	}
	if err = syscall.Flock(int(f.Fd()), syscall.LOCK_EX|syscall.LOCK_NB); err != nil {
		f.Close()
		return nil, err
	}
	return f, nil
}

func (s Store) lock(fn func() error) error {
	if err := os.MkdirAll(s.tasksDir(), 0700); err != nil {
		return err
	}
	f, err := os.OpenFile(filepath.Join(s.tasksDir(), "store.lock"), os.O_CREATE|os.O_RDWR, 0600)
	if err != nil {
		return err
	}
	defer f.Close()
	if err = syscall.Flock(int(f.Fd()), syscall.LOCK_EX); err != nil {
		return err
	}
	defer syscall.Flock(int(f.Fd()), syscall.LOCK_UN)
	return fn()
}

func (s Store) read(id string) (taskRecord, error) {
	var r taskRecord
	if !idPattern.MatchString(id) {
		return r, fmt.Errorf("任务编号无效")
	}
	b, err := os.ReadFile(s.taskPath(id))
	if err != nil {
		return r, err
	}
	err = json.Unmarshal(b, &r)
	if err != nil {
		return r, fmt.Errorf("维护任务记录损坏：%w", err)
	}
	if r.ID != id || r.OldPorts.Validate() != nil || r.NewPorts.Validate() != nil {
		return r, fmt.Errorf("维护任务记录字段无效：%s", id)
	}
	switch r.Kind {
	case "ports", "restart", "update":
	default:
		return r, fmt.Errorf("维护任务类型无效：%s", id)
	}
	switch r.State {
	case "queued", "running", "succeeded", "failed", "rolled-back", "recovery-failed":
	default:
		return r, fmt.Errorf("维护任务状态无效：%s", id)
	}
	return r, nil
}

const panelFileCacheSafeAge = 50 * time.Millisecond

type panelFileStamp struct {
	modUnixNano int64
	chgUnixNano int64
	size        int64
	ino         uint64
}

type panelFileCacheEntry struct {
	stamp panelFileStamp
	rec   taskRecord
}

var (
	panelFileCacheMu  sync.Mutex
	panelFileCache    = map[string]panelFileCacheEntry{}
	panelFileCacheGen uint64
)

func statFileStamp(info os.FileInfo) panelFileStamp {
	mod := info.ModTime().UnixNano()
	st := panelFileStamp{modUnixNano: mod, chgUnixNano: mod, size: info.Size()}
	if raw, ok := info.Sys().(*syscall.Stat_t); ok {
		st.ino = raw.Ino
		st.chgUnixNano = raw.Ctim.Nano()
	}
	return st
}

func cloneUint64Ptr(v *uint64) *uint64 {
	if v == nil {
		return nil
	}
	cp := *v
	return &cp
}

func cloneTaskRecord(r taskRecord) taskRecord {
	if r.Download != nil {
		cp := *r.Download
		r.Download = &cp
	}
	if r.CLIRegistration != nil {
		cp := *r.CLIRegistration
		r.CLIRegistration = &cp
	}
	r.FirewallBefore = slices.Clone(r.FirewallBefore)
	if r.ResourcePlan != nil {
		cp := *r.ResourcePlan
		cp.Targets = slices.Clone(cp.Targets)
		r.ResourcePlan = &cp
	}
	if r.ResourceTargets != nil {
		cp := make([]resourceTarget, len(r.ResourceTargets))
		for i, t := range r.ResourceTargets {
			t.MemoryBytes = cloneUint64Ptr(t.MemoryBytes)
			cp[i] = t
		}
		r.ResourceTargets = cp
	}
	if r.ResourceStops != nil {
		cp := make([]resourceStop, len(r.ResourceStops))
		for i, s := range r.ResourceStops {
			s.Target.MemoryBytes = cloneUint64Ptr(s.Target.MemoryBytes)
			cp[i] = s
		}
		r.ResourceStops = cp
	}
	return r
}

func invalidatePanelFileCache(path string) {
	panelFileCacheMu.Lock()
	panelFileCacheGen++
	delete(panelFileCache, path)
	panelFileCacheMu.Unlock()
}

func (s Store) records() ([]taskRecord, error) {
	ids, err := s.ledger().ReadDirIDs()
	if os.IsNotExist(err) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	rows := make([]taskRecord, 0, len(ids))
	nowNano := time.Now().UnixNano()
	for _, id := range ids {
		path := s.taskPath(id)
		panelFileCacheMu.Lock()
		gen := panelFileCacheGen
		cached, hasCached := panelFileCache[path]
		panelFileCacheMu.Unlock()

		info, statErr := os.Stat(path)
		if statErr == nil && hasCached && cached.stamp == statFileStamp(info) {
			rows = append(rows, cloneTaskRecord(cached.rec))
			continue
		}
		r, err := s.read(id)
		if err != nil {
			return nil, err
		}
		rows = append(rows, r)
		if statErr == nil {
			stamp := statFileStamp(info)
			latestNano := max(stamp.modUnixNano, stamp.chgUnixNano)
			// 仅缓存时间戳已超过内核粗粒度时钟窗口（50ms）的稳定文件，避免与外部 worker 同 tick 写碰撞。
			if nowNano-latestNano > int64(panelFileCacheSafeAge) {
				if afterInfo, afterErr := os.Stat(path); afterErr == nil && statFileStamp(afterInfo) == stamp {
					panelFileCacheMu.Lock()
					if panelFileCacheGen == gen {
						if len(panelFileCache) > 256 {
							clear(panelFileCache)
						}
						panelFileCache[path] = panelFileCacheEntry{
							stamp: stamp,
							rec:   cloneTaskRecord(r),
						}
					}
					panelFileCacheMu.Unlock()
				}
			}
		}
	}
	sort.Slice(rows, func(i, j int) bool { return rows[i].CreatedAt.After(rows[j].CreatedAt) })
	return rows, nil
}

func (s Store) save(r taskRecord) error {
	err := s.ledger().Save(r.ID, r, config.AtomicJSON)
	invalidatePanelFileCache(s.taskPath(r.ID))
	return err
}

func newID() (string, error) {
	b := make([]byte, 16)
	_, err := rand.Read(b)
	return hex.EncodeToString(b), err
}

// appendLog 限制持久化输出；超过上限仍排空进程输出，避免卡住构建进程。
func (s Store) appendLog(id, text string) {
	_ = tasklog.Append(s.logPath(id), text, 2<<20)
}
