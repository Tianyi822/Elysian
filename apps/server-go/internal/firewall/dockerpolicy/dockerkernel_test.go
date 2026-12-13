package dockerpolicy

import (
	"context"
	"errors"
	"reflect"
	"strings"
	"testing"
)

func TestDockerFilterOwnedChangesAndRollback(t *testing.T) {
	original := readDockerFilter("-N DOCKER-USER\n-A FORWARD -j DOCKER-USER\n-A DOCKER-USER -s 192.0.2.1 -j DROP\n")
	policy := stampDockerPolicy(append(dockerEstablished(), "-j DROP"))
	batch := dockerFilterBatch(original, policy, nil)
	if !strings.Contains(batch, "-I DOCKER-USER 1 "+dockerEntry) || strings.Contains(batch, "-I FORWARD") ||
		strings.Contains(batch, "-F DOCKER-USER") {
		t.Fatalf("batch touched an external rule: %s", batch)
	}
	current := original
	current.docker = append([]string{dockerEntry}, current.docker...)
	current.hasInput, current.input = true, policy
	rollback := dockerFilterBatch(current, nil, &original)
	if !strings.Contains(rollback, "-D DOCKER-USER "+dockerEntry) || !strings.Contains(rollback, "-X "+InputChain) ||
		strings.Contains(rollback, "-X DOCKER-USER") || strings.Contains(rollback, "192.0.2.1") {
		t.Fatalf("invalid rollback batch: %s", rollback)
	}
	earlier := original
	earlier.forward = append([]string{"-s 192.0.2.1 -j DROP"}, earlier.forward...)
	batch = dockerFilterBatch(earlier, policy, nil)
	if !strings.Contains(batch, "-I FORWARD 1 "+dockerEntry) || strings.Contains(batch, "-I DOCKER-USER") ||
		strings.Contains(batch, "192.0.2.1") || strings.Contains(batch, "-j DOCKER-USER") {
		t.Fatalf("fallback changed external chain ordering: %s", batch)
	}
}

func TestDockerFilterIPv6FailureRestoresIPv4(t *testing.T) {
	original := "-N DOCKER-USER\n-A FORWARD -j DOCKER-USER\n-A DOCKER-USER -j RETURN\n"
	policy := stampDockerPolicy(append(dockerEstablished(), "-j DROP"))
	installed := "-N " + InputChain + "\n-N DOCKER-USER\n-A FORWARD -j DOCKER-USER\n-A DOCKER-USER " + dockerEntry + "\n-A DOCKER-USER -j RETURN\n"
	for _, rule := range policy {
		installed += "-A " + InputChain + " " + rule + "\n"
	}
	current := readDockerFilter(original)
	var applyOrder []string
	policyV4 := original
	d := &Firewall{cache: make(map[string][]string), run: func(_ context.Context, stdin, program string, args ...string) (string, error) {
		switch program {
		case "iptables":
			return policyV4, nil
		case "ip6tables":
			return original, nil
		}
		if args[len(args)-1] == "--test" {
			applyOrder = append(applyOrder, "test "+program)
			return "", nil
		}
		applyOrder = append(applyOrder, program)
		if program == "ip6tables-restore" && strings.Contains(stdin, "-I DOCKER-USER") {
			return "", errors.New("IPv6 apply failed")
		}
		if program == "iptables-restore" {
			if strings.Contains(stdin, "-I DOCKER-USER") {
				policyV4 = installed
			} else if strings.Contains(stdin, "-X "+InputChain) {
				policyV4 = original
			}
		}
		return "", nil
	}}
	plans := []dockerFilterPlan{
		{binary: "iptables", current: current, rules: policy, batch: dockerFilterBatch(current, policy, nil)},
		{binary: "ip6tables", current: current, rules: policy, batch: dockerFilterBatch(current, policy, nil)},
	}
	err := d.applyDockerFilters(context.Background(), plans)
	wantOrder := []string{"test iptables-restore", "test ip6tables-restore", "iptables-restore", "ip6tables-restore", "ip6tables-restore", "iptables-restore"}
	if err == nil || !strings.Contains(err.Error(), "IPv6 apply failed") || policyV4 != original || !reflect.DeepEqual(applyOrder, wantOrder) {
		t.Fatalf("err=%v v4=%q order=%v", err, policyV4, applyOrder)
	}
}
