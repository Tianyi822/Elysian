package firewall

import (
	"reflect"
	"strings"
	"testing"

	"elysian/server/internal/firewall/dockerpolicy"
)

func TestProjectDockerInput(t *testing.T) {
	user := `:ufw-user-input - [0:0]
-A ufw-user-input -i eth0 -s 192.0.2.2 -p tcp -d 198.51.100.1 --dport 12080 -j DROP
-A ufw-user-input -p tcp -m multiport --dports 12080,12443,15000:15003 -j ACCEPT
-A ufw-user-input -p udp --dport 3478 -s 192.0.2.0/24 -j ACCEPT
-A ufw-user-input -p tcp --dport 26755 -m conntrack --ctstate NEW -m recent --set
-A ufw-user-input -p tcp --dport 26755 -m conntrack --ctstate NEW -m recent --update --seconds 30 --hitcount 6 -j ufw-user-limit
-A ufw-user-input -p tcp --dport 26755 -j ufw-user-limit-accept
-A ufw-user-input -p tcp --dport 40223 -j ufw-user-logging-input
-A ufw-user-input -p tcp --dport 40223 -j REJECT --reject-with tcp-reset
-A ufw-user-output -p tcp --dport 9999 -j ACCEPT
-A ufw-user-forward -p udp --dport 9999 -j ACCEPT
COMMIT
`
	forward := ForwardSpec{Protocol: "tcp", Port: "3100", TargetHost: "203.0.113.2", TargetPort: 3000}
	before := setForwardSection("", []ForwardSpec{forward})
	got, err := dockerpolicy.ProjectInput(user, before, false)
	if err != nil {
		t.Fatal(err)
	}
	want := []string{
		"-m conntrack --ctstate ESTABLISHED,RELATED -j RETURN",
		"-p tcp -d 203.0.113.2 --dport 3000 -m conntrack --ctorigdstport 3100 -j RETURN",
		"-i eth0 -s 192.0.2.2 -p tcp -m conntrack --ctorigdst 198.51.100.1 --ctorigdstport 12080 -j DROP",
		"-p tcp -m conntrack --ctorigdstport 12080 -j RETURN",
		"-p tcp -m conntrack --ctorigdstport 12443 -j RETURN",
		"-p tcp -m conntrack --ctorigdstport 15000:15003 -j RETURN",
		"-p udp -s 192.0.2.0/24 -m conntrack --ctorigdstport 3478 -j RETURN",
		"-p tcp -m conntrack --ctstate NEW --ctorigdstport 26755 -m recent --set",
		"-p tcp -m conntrack --ctstate NEW --ctorigdstport 26755 -m recent --update --seconds 30 --hitcount 6 -j REJECT",
		"-p tcp -m conntrack --ctorigdstport 26755 -j RETURN",
		"-p tcp -m conntrack --ctorigdstport 40223 -j REJECT --reject-with tcp-reset",
		"-j DROP",
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("got:\n%s\nwant:\n%s", strings.Join(got, "\n"), strings.Join(want, "\n"))
	}
	if _, err := dockerpolicy.ProjectInput(user+"-A ufw-user-input -m set --match-set policy src -j DROP\n", before, false); err == nil {
		t.Fatal("unsupported input match was silently omitted")
	}
}

func TestProjectDockerScanIPv6(t *testing.T) {
	before, err := setScanSection("*filter\n:ufw6-before-input - [0:0]\nCOMMIT\n", true,
		ScanConfig{Ports: []float64{12080, 12443}, WindowSeconds: 30, HitCount: 3, BanSeconds: 60}, "v6")
	if err != nil {
		t.Fatal(err)
	}
	user := ":ufw6-user-input - [0:0]\n-A ufw6-user-input -d 2001:db8::1 -p tcp --dport 12080 -j ACCEPT\nCOMMIT\n"
	rules, err := dockerpolicy.ProjectInput(user, before, true)
	if err != nil {
		t.Fatal(err)
	}
	if len(rules) != 9 || !strings.Contains(rules[1], "--ctorigdstport 12080 -m recent --name ELYSIAN_SCAN_BANNED6") ||
		!strings.Contains(rules[4], "--name ELYSIAN_SCAN_BANNED6 --set -j DROP") ||
		rules[7] != "-p tcp -m conntrack --ctorigdst 2001:db8::1 --ctorigdstport 12080 -j RETURN" {
		t.Fatalf("unexpected IPv6 scan ordering: %v", rules)
	}
}
