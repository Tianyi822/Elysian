package websites

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/url"
	"strconv"
	"strings"
	"time"
)

func (h *healthCheck) UnmarshalJSON(raw []byte) error {
	var cfg struct {
		Mode           string
		Path           *string
		ExpectedStatus *int
		TimeoutSeconds *int
	}
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&cfg); err != nil {
		return err
	}
	*h = healthCheck{Mode: cfg.Mode}
	if cfg.Mode == "http" {
		h.Path, h.ExpectedStatus, h.TimeoutSeconds = "/", 200, 30
		if cfg.Path != nil {
			h.Path = *cfg.Path
		}
		if cfg.ExpectedStatus != nil {
			h.ExpectedStatus = *cfg.ExpectedStatus
		}
		if cfg.TimeoutSeconds != nil {
			h.TimeoutSeconds = *cfg.TimeoutSeconds
		}
	} else if cfg.Path != nil || cfg.ExpectedStatus != nil || cfg.TimeoutSeconds != nil {
		return errors.New("仅 HTTP 检查可配置路径、状态码和超时")
	}
	return nil
}

func validateHealthCheck(h *healthCheck) error {
	if h == nil || h.Mode == "tcp" {
		return nil
	}
	if h.Mode != "http" {
		return errors.New("就绪检查仅支持 TCP 和 HTTP")
	}
	u, err := url.ParseRequestURI(h.Path)
	decoded, unescapeErr := url.PathUnescape(h.Path)
	if err != nil || u.Host != "" || u.IsAbs() || !strings.HasPrefix(h.Path, "/") || strings.HasPrefix(u.Path, "//") ||
		unescapeErr != nil || strings.ContainsAny(decoded, "\\\r\n\x00") || strings.ContainsAny(h.Path, " #\t") || len(h.Path) > 1024 {
		return errors.New("HTTP 检查路径必须是以单个 / 开头的站内路径")
	}
	if h.ExpectedStatus < 200 || h.ExpectedStatus > 499 {
		return errors.New("期望状态码须在 200–499 之间")
	}
	if h.TimeoutSeconds < 5 || h.TimeoutSeconds > 120 {
		return errors.New("HTTP 检查超时须在 5–120 秒之间")
	}
	return nil
}

func readinessLabel(h *healthCheck) string {
	if h == nil || h.Mode == "tcp" {
		return "仅验证 TCP 端口可连接"
	}
	return fmt.Sprintf("HTTP 就绪检查通过（%d）", h.ExpectedStatus)
}

func probeCommand(port int, h *healthCheck) ([]string, time.Duration) {
	const address = `addr=$(ip -4 -o addr show dev eth0 | awk '{print $4}' | cut -d/ -f1)
test -n "$addr" || exit 1
`
	if h == nil || h.Mode == "tcp" {
		return []string{"sh", "-c", address + `for i in $(seq 1 60); do
    if nc -w 1 "$addr" "$1" </dev/null; then exit 0; fi
    sleep 1
done
exit 1`, "probe", strconv.Itoa(port)}, 75 * time.Second
	}
	// 只读取状态码。路径经 argv 传递，禁用 URL 展开、代理、配置文件和自动重定向。
	return []string{"sh", "-c", address + `while :; do
    code=$(curl -q -gs --noproxy '*' --max-time 2 -o /dev/null -w '%{http_code}' "http://$addr:$1$2")
    rc=$?
    echo "$code"
    if [ "$rc" -eq 0 ] && [ "$code" = "$3" ]; then exit 0; fi
    sleep 1
done`, "probe", strconv.Itoa(port), h.Path, strconv.Itoa(h.ExpectedStatus)}, time.Duration(h.TimeoutSeconds) * time.Second
}

func (m *deploymentManager) ready(ctx context.Context, row WebsiteRecord, taskID string) (result error) {
	port := row.Port
	if staticSite(row) {
		return m.service.verifyStatic(ctx, row)
	}
	var check *healthCheck
	if row.CurrentRelease != nil {
		check = row.CurrentRelease.HealthCheck
	}
	if err := validateHealthCheck(check); err != nil {
		return err
	}
	cmd, timeout := probeCommand(port, check)
	body := map[string]any{
		"Image": websiteProbeImage, "User": "65532:65532", "Cmd": cmd, "Entrypoint": []string{},
		"Labels":     map[string]string{"elysian.managed": "true", "elysian.website.probe": "true", "elysian.website.deployment-owner": m.engine.owner},
		"HostConfig": map[string]any{"NetworkMode": "container:" + stringOrEmpty(row.ContainerID), "CapDrop": []string{"ALL"}, "SecurityOpt": []string{"no-new-privileges:true"}, "Memory": 64 << 20, "PidsLimit": 64},
	}
	out, err := m.engine.json(ctx, "POST", "/containers/create", body)
	if err != nil {
		return err
	}
	id, _ := out["Id"].(string)
	if !containerIDPattern.MatchString(id) {
		return errors.New("探测容器 ID 无效")
	}
	if err = m.trackAuxContainer(taskID, id); err != nil {
		return errors.Join(err, m.engine.remove(id))
	}
	defer func() { result = errors.Join(result, m.removeTaskContainer(taskID, id)) }()
	start := time.Now()
	probeCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	var output bytes.Buffer
	var writer io.Writer = io.Discard
	if check != nil && check.Mode == "http" {
		writer = &output
	}
	err = m.engine.run(probeCtx, id, writer)
	if check != nil && check.Mode == "http" {
		status := "无响应"
		for _, code := range strings.Fields(output.String()) {
			if n, e := strconv.Atoi(code); e == nil && n >= 100 && n <= 599 {
				status = code
			}
		}
		detail := fmt.Sprintf("HTTP 就绪检查，期望 %d，最后响应 %s，耗时 %d ms", check.ExpectedStatus, status, time.Since(start).Milliseconds())
		m.log(taskID, detail)
		if err != nil {
			if probeCtx.Err() != nil {
				err = probeCtx.Err()
			}
			return fmt.Errorf("%s，检查未通过：%w", detail, err)
		}
	} else if err != nil {
		return fmt.Errorf("内部端口 %d 未就绪：%w", port, err)
	}
	return nil
}
