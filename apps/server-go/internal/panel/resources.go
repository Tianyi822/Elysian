package panel

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"sort"
	"time"

	"elysian/server/internal/config"
	"elysian/server/internal/shared"
)

const requiredBuildMemory = uint64(1536 << 20) // 仅用于旧构建任务与其恢复记录。
const requiredSourceBuildMemory = uint64(768 << 20)
const requiredUpdateMemory = uint64(128 << 20)
const requiredUpdateDisk = uint64(1 << 30)
const resourcePreflightTTL = 5 * time.Minute

type ResourceMemory struct {
	TotalBytes     uint64 `json:"totalBytes"`
	AvailableBytes uint64 `json:"availableBytes"`
	RequiredBytes  uint64 `json:"requiredBytes"`
	SwapTotalBytes uint64 `json:"swapTotalBytes"`
	SwapFreeBytes  uint64 `json:"swapFreeBytes"`
}
type ResourceCandidate struct {
	ID             string  `json:"id"`
	Kind           string  `json:"kind"`
	Name           string  `json:"name"`
	MemoryBytes    *uint64 `json:"memoryBytes"`
	Recommended    bool    `json:"recommended"`
	DisabledReason string  `json:"disabledReason,omitempty"`
}
type ResourcePreflight struct {
	ID        string         `json:"id"`
	ExpiresAt time.Time      `json:"expiresAt"`
	Memory    ResourceMemory `json:"memory"`
	Disk      struct {
		AvailableBytes uint64 `json:"availableBytes"`
	} `json:"disk"`
	Load                 [3]float64          `json:"load"`
	ActiveAgentRuns      int                 `json:"activeAgentRuns"`
	Candidates           []ResourceCandidate `json:"candidates"`
	NeedsRelease         bool                `json:"needsRelease"`
	StopPanelRecommended bool                `json:"stopPanelRecommended"`
	BlockedReason        string              `json:"blockedReason,omitempty"`
}
type ResourcePlan struct {
	PreflightID string   `json:"preflightId"`
	Targets     []string `json:"targets"`
	StopPanel   bool     `json:"stopPanel"`
}
type resourceTarget struct {
	ResourceCandidate
	Identity   string `json:"identity"`
	Generation string `json:"generation"`
}
type resourceStop struct {
	Target     resourceTarget `json:"target"`
	Stopped    bool           `json:"stopped"`
	Restored   bool           `json:"restored"`
	Generation string         `json:"generation"`
}
type resourceState struct {
	Running              bool
	Identity, Generation string
}
type resourceObservation struct {
	Memory          ResourceMemory
	DiskAvailable   uint64
	Load            [3]float64
	ActiveAgentRuns int
}

// 测试宿主可选；真实系统宿主始终强制执行资源检查。
type resourceHost interface {
	ObserveResources(context.Context) (resourceObservation, error)
	ResourceCandidates(context.Context) ([]resourceTarget, error)
	InspectResource(context.Context, resourceTarget) (resourceState, error)
	SetResourceRunning(context.Context, resourceTarget, bool) error
	PrepareResourceRecovery(context.Context, string, string) error
}
type resourcePreflightRecord struct {
	ResourcePreflight
	Delivery     string           `json:"delivery,omitempty"`
	Source       UpdateSource     `json:"source"`
	Channel      UpdateChannel    `json:"channel"`
	TargetCommit string           `json:"targetCommit"`
	ReleaseTag   string           `json:"releaseTag"`
	Targets      []resourceTarget `json:"targets"`
}

func (s Store) resourcePreflightPath(id string) string {
	return filepath.Join(s.tasksDir(), "preflights", id+".json")
}
func sameResourcePlan(a, b *ResourcePlan) bool { return reflect.DeepEqual(a, b) }

func validateResourcePlan(plan *ResourcePlan) error {
	if plan == nil {
		return nil
	}
	if !idPattern.MatchString(plan.PreflightID) || len(plan.Targets) > 256 {
		return shared.InvalidRequest("资源预检或停止清单无效")
	}
	seen := map[string]bool{}
	for _, id := range plan.Targets {
		if id == "" || seen[id] {
			return shared.InvalidRequest("资源停止清单包含空白或重复对象")
		}
		seen[id] = true
	}
	return nil
}
func (m Manager) checkedUpdate(input submitInput) error {
	var u Update
	b, err := os.ReadFile(m.Store.updateCheckPath(input.Channel, input.Source))
	if err != nil || json.Unmarshal(b, &u) != nil || u.Repository != panelRepository || normalizeChannel(u.Channel) != input.Channel || normalizeSource(u.Source) != input.Source || delivery(u.Delivery) != delivery(input.Delivery) || !u.Available || !commitPattern.MatchString(input.TargetCommit) || u.TargetCommit != input.TargetCommit || u.ReleaseTag != input.ReleaseTag || (input.Channel == ChannelRelease && u.ReleaseTag == "") {
		return shared.InvalidRequest("请先检查更新，再提交已检查的目标版本")
	}
	return nil
}
func (m Manager) PreflightUpdate(ctx context.Context, input submitInput) (ResourcePreflight, error) {
	var out ResourcePreflight
	if !m.Enabled || !m.Host.Available() {
		return out, shared.Unavailable("仅支持 systemd 安装版")
	}
	input.Source, input.Channel, input.Delivery = normalizeSource(input.Source), normalizeChannel(input.Channel), delivery(input.Delivery)
	if !validSource(input.Source) {
		return out, shared.InvalidRequest("更新来源无效，请重新检查更新")
	}
	if input.Delivery != PrecompiledDelivery && (input.Delivery != SourceDelivery || input.Source != SourceGitee) {
		return out, shared.InvalidRequest("更新交付类型无效，请重新检查更新")
	}
	if input.Channel != ChannelRelease || input.ResourcePlan != nil || input.RequestID != "" {
		return out, shared.InvalidRequest("资源预检参数无效")
	}
	if err := m.checkedUpdate(input); err != nil {
		return out, err
	}
	host, ok := m.Host.(resourceHost)
	if !ok {
		return out, shared.Unavailable("资源预检不可用")
	}
	ctx, cancel := context.WithTimeout(ctx, 20*time.Second)
	defer cancel()
	observed, err := host.ObserveResources(ctx)
	if err != nil {
		return out, err
	}
	id, err := newID()
	if err != nil {
		return out, err
	}
	required := requiredUpdateMemory
	if input.Delivery == SourceDelivery {
		required = requiredSourceBuildMemory
	}
	observed.Memory.RequiredBytes = required
	out = ResourcePreflight{ID: id, ExpiresAt: time.Now().UTC().Add(resourcePreflightTTL), Memory: observed.Memory, Load: observed.Load, ActiveAgentRuns: observed.ActiveAgentRuns, Candidates: []ResourceCandidate{}}
	out.Disk.AvailableBytes = observed.DiskAvailable
	var targets []resourceTarget
	if input.Delivery == SourceDelivery && observed.Memory.AvailableBytes < required {
		out.NeedsRelease = true
		var candidateErr error
		targets, candidateErr = host.ResourceCandidates(ctx)
		if candidateErr != nil {
			return out, candidateErr
		}
		sort.SliceStable(targets, func(i, j int) bool {
			left, right := uint64(0), uint64(0)
			if targets[i].MemoryBytes != nil {
				left = *targets[i].MemoryBytes
			}
			if targets[j].MemoryBytes != nil {
				right = *targets[j].MemoryBytes
			}
			if left != right {
				return left > right
			}
			return targets[i].ID < targets[j].ID
		})
		var released uint64
		for _, target := range targets {
			out.Candidates = append(out.Candidates, target.ResourceCandidate)
			if target.DisabledReason == "" && target.MemoryBytes != nil && released < required-observed.Memory.AvailableBytes {
				out.Candidates[len(out.Candidates)-1].Recommended = true
				released += *target.MemoryBytes
			}
		}
		out.StopPanelRecommended = released < required-observed.Memory.AvailableBytes || len(out.Candidates) == 0
	}
	if observed.Memory.AvailableBytes < requiredUpdateMemory || observed.DiskAvailable < requiredUpdateDisk {
		if input.Delivery == SourceDelivery {
			out.BlockedReason = "源码构建至少需要 768 MiB 可用内存和 1 GiB 可用磁盘，请先释放磁盘空间后重新检查"
		} else {
			out.BlockedReason = "预编译更新需要至少 128 MiB 可用内存和 1 GiB 可用磁盘，请释放资源后重新检查；不会停止其他业务"
		}
	}
	record := resourcePreflightRecord{ResourcePreflight: out, Delivery: input.Delivery, Source: input.Source, Channel: input.Channel, TargetCommit: input.TargetCommit, ReleaseTag: input.ReleaseTag, Targets: targets}
	if err = os.MkdirAll(filepath.Dir(m.Store.resourcePreflightPath(id)), 0700); err != nil {
		return out, err
	}
	if err = config.AtomicJSON(m.Store.resourcePreflightPath(id), record); err != nil {
		return out, err
	}
	// 仅过期预览快照；待处理任务已经携带精确选定的身份。
	entries, _ := os.ReadDir(filepath.Dir(m.Store.resourcePreflightPath(id)))
	for _, entry := range entries {
		if info, e := entry.Info(); e == nil && info.Mode().IsRegular() && time.Since(info.ModTime()) > resourcePreflightTTL {
			_ = os.Remove(filepath.Join(filepath.Dir(m.Store.resourcePreflightPath(id)), entry.Name()))
		}
	}
	return out, nil
}
func (m Manager) resourceTargets(input submitInput) ([]resourceTarget, error) {
	if input.ResourcePlan == nil {
		return nil, nil
	}
	b, err := os.ReadFile(m.Store.resourcePreflightPath(input.ResourcePlan.PreflightID))
	if err != nil {
		return nil, shared.InvalidRequest("资源预检已失效，请重新检查并确认停止清单")
	}
	var p resourcePreflightRecord
	if json.Unmarshal(b, &p) != nil || p.ID != input.ResourcePlan.PreflightID || p.Delivery != delivery(input.Delivery) || p.BlockedReason != "" || !time.Now().Before(p.ExpiresAt) || p.Source != input.Source || p.Channel != input.Channel || p.TargetCommit != input.TargetCommit || p.ReleaseTag != input.ReleaseTag {
		return nil, shared.InvalidRequest("资源预检已失效或更新目标已变化，请重新检查")
	}
	if !p.NeedsRelease && (len(input.ResourcePlan.Targets) > 0 || input.ResourcePlan.StopPanel) {
		return nil, shared.InvalidRequest("本次实测内存充足，无需停止业务资源")
	}
	if p.NeedsRelease && len(input.ResourcePlan.Targets) == 0 && !input.ResourcePlan.StopPanel {
		return nil, shared.InvalidRequest("资源不足，请至少确认一项业务资源或提前停止面板")
	}
	byID := map[string]resourceTarget{}
	for _, target := range p.Targets {
		byID[target.ID] = target
	}
	targets := []resourceTarget{}
	for _, id := range input.ResourcePlan.Targets {
		target, ok := byID[id]
		if !ok || target.DisabledReason != "" || target.Identity == "" {
			return nil, shared.InvalidRequest("停止清单包含不可停止或不属于本次预检的对象")
		}
		targets = append(targets, target)
	}
	return targets, nil
}
func (r taskRecord) resourcesPending() bool {
	if r.PanelStopIntent && !r.PanelRestored {
		return true
	}
	for _, stop := range r.ResourceStops {
		if !stop.Restored {
			return true
		}
	}
	return false
}
func resourceError(available, required uint64) error {
	return fmt.Errorf("源码构建至少需要 %.0f MiB 可用内存，当前 %.0f MiB；请重新预检并确认停止清单，未扩大停机范围", float64(required)/(1<<20), float64(available)/(1<<20))
}
