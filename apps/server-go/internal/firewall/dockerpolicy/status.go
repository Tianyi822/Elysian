package dockerpolicy

import (
	"context"
	"fmt"
	"regexp"
	"strings"
)

// FirewallPaths 系统侧规则文件路径（ufw 自己的文件，面板原位读写）。
type FirewallPaths struct {
	DefaultUfw    string
	BeforeRules   string
	BeforeRulesV6 string
	UfwConf       string
}

// defaultFirewallPaths DEFAULT_FIREWALL_PATHS。
func DefaultPaths() FirewallPaths {
	return FirewallPaths{
		DefaultUfw:    "/etc/default/ufw",
		BeforeRules:   "/etc/ufw/before.rules",
		BeforeRulesV6: "/etc/ufw/before6.rules",
		UfwConf:       "/etc/ufw/ufw.conf",
	}
}

var defaultFirewallPaths = DefaultPaths()
var (
	reStatusLine = regexp.MustCompile(`(?m)^Status:\s*(\S+)`)
	reIpv6Line   = regexp.MustCompile(`(?m)^IPV6=(yes|no)`)
)

func Active(stdout string) (bool, error) {
	statusMatch := reStatusLine.FindStringSubmatch(stdout)
	if statusMatch == nil {
		return false, fmt.Errorf("ufw status 输出无效：缺少 Status 行")
	}
	return statusMatch[1] == "active", nil
}

// IPv6Enabled 读 /etc/default/ufw 的 IPV6 取值（缺省视为 yes）。
func IPv6Enabled(defaultUfw string) bool {
	m := reIpv6Line.FindStringSubmatch(defaultUfw)
	return m == nil || m[1] != "no"
}

type Status struct {
	State          string `json:"state"`
	KernelVerified bool   `json:"kernelVerified"`
}

func (d *Firewall) GuardStatus(ctx context.Context) Status {
	raw, err := d.run(ctx, "", "ufw", "status", "verbose")
	if err != nil {
		return Status{State: "unknown"}
	}
	active, err := Active(raw)
	if err != nil {
		return Status{State: "unknown"}
	}
	if !active {
		return Status{State: "disabled"}
	}
	result := Status{State: "degraded"}
	conf, err := d.read(defaultFirewallPaths.UfwConf)
	if err != nil || Setting(string(conf), "ENABLED") != "yes" {
		return result
	}
	plans, err := d.dockerPlans(ctx, false, false, false)
	if err != nil || len(plans) != 0 {
		return result
	}
	result.KernelVerified = true
	owned, err := Installed()
	if err != nil || !owned {
		return result
	}
	// On v1 (including the production recovery drop-in), the original unit
	// still runs the watcher. For v2 the compatibility unit only runs sync.
	unit := dockerFirewallService
	if installed, err := ownedSystemdFile(dockerWatchFile, dockerWatchUnit); err == nil && installed {
		unit = dockerWatchService
	} else if err != nil {
		return result
	}
	if out, err := d.run(ctx, "", "systemctl", "is-active", unit); err == nil && strings.TrimSpace(out) == "active" {
		result.State = "verified"
	}
	return result
}
