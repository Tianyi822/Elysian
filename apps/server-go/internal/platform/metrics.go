package platform

import (
	"context"
	"math"
	"os"
	"runtime"
	"strconv"
	"strings"
	"time"

	"elysian/server/internal/paths"
)

// 宿主指标只读采样：内存、CPU 使用率与负载、关键挂载点磁盘占用（memory.go 的同一口径）。
// 读数来自 /proc 与 statfs，属 Linux 内核视角；容器内代表容器命名空间，不冒充物理宿主。
// 磁盘只报根与面板数据目录两个挂载点，不枚举全部分区，也不提供逐容器资源统计。
const (
	cpuSampleInterval = 200 * time.Millisecond
	loadAverageFields = 3
)

type platformMetricsSample struct {
	SampledAt string         `json:"sampledAt"`
	Memory    *metricsMemory `json:"memory,omitempty"`
	CPU       *metricsCPU    `json:"cpu,omitempty"`
	Disks     []metricsDisk  `json:"disks"`
}

type metricsMemory struct {
	TotalMb     float64  `json:"totalMb"`
	AvailableMb *float64 `json:"availableMb,omitempty"`
	UsedMb      *float64 `json:"usedMb,omitempty"`
	UsedPercent *float64 `json:"usedPercent,omitempty"`
}

type metricsCPU struct {
	Cores        int      `json:"cores"`
	UsagePercent *float64 `json:"usagePercent,omitempty"`
	Load1        *float64 `json:"load1,omitempty"`
	Load5        *float64 `json:"load5,omitempty"`
	Load15       *float64 `json:"load15,omitempty"`
}

type metricsDisk struct {
	Mount       string  `json:"mount"`
	Role        string  `json:"role"`
	TotalMb     float64 `json:"totalMb"`
	UsedMb      float64 `json:"usedMb"`
	FreeMb      float64 `json:"freeMb"`
	UsedPercent float64 `json:"usedPercent"`
}

type diskUsage struct {
	TotalBytes uint64
	UsedBytes  uint64
	FreeBytes  uint64
	// Device 是 statfs 返回的文件系统标识（Fsid），用于优先去重。
	Device string
}

// hostMetricsSource 是采样用到的全部外部依赖；测试注入固定 /proc 内容与假 statfs，
// wait 直接跳过两次 CPU 读数之间的间隔。
type hostMetricsSource struct {
	readFile       func(string) ([]byte, error)
	statfs         func(string) (diskUsage, error)
	wait           func(time.Duration)
	waitCtx        func(context.Context, time.Duration) error
	now            func() time.Time
	readProcessCPU func() (processCPUCounter, bool)
	numCPU         func() int
}

func defaultHostMetricsSource() hostMetricsSource {
	return hostMetricsSource{
		readFile:       os.ReadFile,
		statfs:         statfsUsage,
		wait:           time.Sleep,
		waitCtx:        waitContext,
		now:            time.Now,
		readProcessCPU: readProcessCPUCounter,
		numCPU:         runtime.NumCPU,
	}
}

func waitContext(ctx context.Context, d time.Duration) error {
	if ctx == nil {
		time.Sleep(d)
		return nil
	}
	timer := time.NewTimer(d)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-timer.C:
		return nil
	}
}

func (s hostMetricsSource) sleep(ctx context.Context, d time.Duration) error {
	if s.waitCtx != nil {
		return s.waitCtx(ctx, d)
	}
	if s.wait != nil {
		s.wait(d)
		if ctx != nil {
			return ctx.Err()
		}
		return nil
	}
	return waitContext(ctx, d)
}

func readHostMetrics(src hostMetricsSource) platformMetricsSample {
	_, host, _ := samplePlatformWindow(context.Background(), src, false, true)
	if host == nil {
		return platformMetricsSample{SampledAt: src.now().UTC().Format(time.RFC3339Nano), Disks: []metricsDisk{}}
	}
	return *host
}

// samplePlatformWindow 在单次 200ms 采样窗口内同步采集进程 CPU（可选）与宿主指标（可选）。
// 两者同采时共用同一次等待，避免双倍阻塞并使时间窗口严格对齐。
func samplePlatformWindow(ctx context.Context, src hostMetricsSource, wantProcessCPU, wantHost bool) (*processCPUSample, *platformMetricsSample, error) {
	nowFn := src.now
	if nowFn == nil {
		nowFn = time.Now
	}
	procRead := src.readProcessCPU
	if procRead == nil {
		procRead = readProcessCPUCounter
	}
	numCPU := src.numCPU
	if numCPU == nil {
		numCPU = runtime.NumCPU
	}

	var procFirst processCPUCounter
	procOK := false
	var procStarted time.Time
	if wantProcessCPU {
		procStarted = nowFn()
		procFirst, procOK = procRead()
	}

	var hostFirst cpuCounter
	var hostCores int
	hostCPUOK := false
	if wantHost && src.readFile != nil {
		hostFirst, hostCores, hostCPUOK = parseCPUStat(src.readFile)
	}

	if procOK || hostCPUOK {
		if err := src.sleep(ctx, cpuSampleInterval); err != nil {
			return nil, nil, err
		}
	}

	var procSample *processCPUSample
	if wantProcessCPU && procOK {
		if procSecond, ok := procRead(); ok {
			wall := nowFn().Sub(procStarted)
			cores := numCPU()
			if cores < 1 && hostCores > 0 {
				cores = hostCores
			}
			if computed, ok := computeProcessCPU(procFirst, procSecond, wall, cores); ok {
				procSample = &computed
			}
		}
	}

	var hostSample *platformMetricsSample
	if wantHost {
		sample := platformMetricsSample{SampledAt: nowFn().UTC().Format(time.RFC3339Nano), Disks: []metricsDisk{}}
		if src.readFile != nil {
			if memory, ok := readMetricsMemory(src.readFile); ok {
				sample.Memory = &memory
			}
			if hostCPUOK {
				if hostSecond, _, ok := parseCPUStat(src.readFile); ok {
					out := metricsCPU{Cores: hostCores}
					if load1, load5, load15, ok := readLoadAverage(src.readFile); ok {
						out.Load1, out.Load5, out.Load15 = valuePtr(load1), valuePtr(load5), valuePtr(load15)
					}
					if hostSecond.total > hostFirst.total {
						idle, total := hostSecond.idle-hostFirst.idle, hostSecond.total-hostFirst.total
						if idle <= total {
							out.UsagePercent = valuePtr(roundPercent((1 - float64(idle)/float64(total)) * 100))
						}
					}
					sample.CPU = &out
				}
			}
		}
		if src.statfs != nil {
			sample.Disks = readMetricsDisks(src.statfs)
		}
		hostSample = &sample
	}

	if ctx != nil && ctx.Err() != nil {
		return nil, nil, ctx.Err()
	}
	return procSample, hostSample, nil
}

// 内存总量必读，可用量缺失或越界时只报总量；不用空闲量冒充可用量（与 memory.go 同源）。
func readMetricsMemory(readFile func(string) ([]byte, error)) (metricsMemory, bool) {
	data, err := readFile("/proc/meminfo")
	if err != nil {
		return metricsMemory{}, false
	}
	values := map[string]uint64{}
	for _, line := range strings.Split(string(data), "\n") {
		fields := strings.Fields(line)
		if len(fields) != 3 || fields[2] != "kB" {
			continue
		}
		value, err := strconv.ParseUint(fields[1], 10, 64)
		if err != nil {
			continue
		}
		values[strings.TrimSuffix(fields[0], ":")] = value * 1024
	}
	total, ok := values["MemTotal"]
	if !ok || total == 0 {
		return metricsMemory{}, false
	}
	out := metricsMemory{TotalMb: roundMb(total)}
	available, ok := values["MemAvailable"]
	if !ok || available > total {
		return out, true
	}
	used := total - available
	out.AvailableMb = valuePtr(roundMb(available))
	out.UsedMb = valuePtr(roundMb(used))
	out.UsedPercent = valuePtr(roundPercent(float64(used) / float64(total) * 100))
	return out, true
}

type cpuCounter struct{ idle, total uint64 }

func parseCPUStat(readFile func(string) ([]byte, error)) (cpuCounter, int, bool) {
	data, err := readFile("/proc/stat")
	if err != nil {
		return cpuCounter{}, 0, false
	}
	var counter cpuCounter
	cores := 0
	found := false
	for _, line := range strings.Split(string(data), "\n") {
		fields := strings.Fields(line)
		if len(fields) < 2 || !strings.HasPrefix(fields[0], "cpu") {
			continue
		}
		name := strings.TrimPrefix(fields[0], "cpu")
		if name != "" {
			if allDigits(name) {
				cores++
			}
			continue
		}
		if len(fields) < 5 {
			return cpuCounter{}, 0, false
		}
		var total, idle uint64
		for i := 1; i < len(fields); i++ {
			value, err := strconv.ParseUint(fields[i], 10, 64)
			if err != nil {
				return cpuCounter{}, 0, false
			}
			total += value
			if i == 4 || i == 5 {
				idle += value
			}
		}
		if total == 0 {
			return cpuCounter{}, 0, false
		}
		counter = cpuCounter{idle: idle, total: total}
		found = true
	}
	return counter, cores, found
}

func readLoadAverage(readFile func(string) ([]byte, error)) (float64, float64, float64, bool) {
	data, err := readFile("/proc/loadavg")
	if err != nil {
		return 0, 0, 0, false
	}
	fields := strings.Fields(string(data))
	if len(fields) < loadAverageFields {
		return 0, 0, 0, false
	}
	values := make([]float64, loadAverageFields)
	for i := range values {
		value, err := strconv.ParseFloat(fields[i], 64)
		if err != nil || value < 0 || math.IsInf(value, 0) || math.IsNaN(value) {
			return 0, 0, 0, false
		}
		values[i] = value
	}
	return values[0], values[1], values[2], true
}

// 磁盘只报根与面板数据目录；非空设备标识相同，或原始容量三项完全相同时仅保留根目录。
// 容量相同仅用于展示去重，不代表已确认是同一物理设备；statfs 跟随符号链接。
// 单项不可读或总容量为零时只跳过该项，不伪造读数。
func readMetricsDisks(statfs func(string) (diskUsage, error)) []metricsDisk {
	out := []metricsDisk{}
	var rootUsage diskUsage
	for _, mount := range []struct{ role, path string }{
		{"根文件系统", "/"},
		{"面板数据目录", paths.ElysianHome},
	} {
		usage, err := statfs(mount.path)
		if err != nil || usage.TotalBytes == 0 {
			continue
		}
		if mount.path == "/" {
			rootUsage = usage
		} else if rootUsage.TotalBytes > 0 {
			sameDevice := rootUsage.Device != "" && usage.Device == rootUsage.Device
			sameUsage := usage.TotalBytes == rootUsage.TotalBytes && usage.UsedBytes == rootUsage.UsedBytes && usage.FreeBytes == rootUsage.FreeBytes
			if sameDevice || sameUsage {
				continue
			}
		}
		disk := metricsDisk{
			Mount:   mount.path,
			Role:    mount.role,
			TotalMb: roundMb(usage.TotalBytes),
			UsedMb:  roundMb(usage.UsedBytes),
			FreeMb:  roundMb(usage.FreeBytes),
		}
		if denominator := usage.UsedBytes + usage.FreeBytes; denominator > 0 {
			disk.UsedPercent = roundPercent(float64(usage.UsedBytes) / float64(denominator) * 100)
		}
		out = append(out, disk)
	}
	return out
}

func allDigits(value string) bool {
	if value == "" {
		return false
	}
	for _, r := range value {
		if r < '0' || r > '9' {
			return false
		}
	}
	return true
}

func roundMb(bytes uint64) float64 {
	return roundPercent(float64(bytes) / bytesPerMiB)
}

func roundPercent(value float64) float64 {
	return math.Round(value*10) / 10
}

func valuePtr(value float64) *float64 { return &value }
