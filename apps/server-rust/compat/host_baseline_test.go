// Copied only into a temporary checkout of the frozen Go baseline by verify-go.sh.
package platform

import (
	"encoding/json"
	"os"
	"reflect"
	"testing"
	"time"

	"elysian/server/internal/paths"
)

func TestRustHostFixtures(t *testing.T) {
	data, err := os.ReadFile("/fixtures/host.json")
	if err != nil {
		t.Fatal(err)
	}
	var cases []struct {
		Name  string
		Input struct {
			Memory, First, Second, Load string
			Root, Data                  []json.RawMessage
		}
		Expected any
	}
	if err := json.Unmarshal(data, &cases); err != nil {
		t.Fatal(err)
	}
	for _, tc := range cases {
		t.Run(tc.Name, func(t *testing.T) {
			files := map[string]string{"/proc/meminfo": tc.Input.Memory, "/proc/stat": tc.Input.First, "/proc/loadavg": tc.Input.Load}
			src := hostMetricsSource{
				now:  func() time.Time { return time.Date(2026, 10, 17, 2, 0, 0, 0, time.UTC) },
				wait: func(time.Duration) { files["/proc/stat"] = tc.Input.Second },
				readFile: func(path string) ([]byte, error) {
					if files[path] == "" {
						return nil, os.ErrNotExist
					}
					return []byte(files[path]), nil
				},
				statfs: func(path string) (diskUsage, error) {
					fields := tc.Input.Root
					if path == paths.ElysianHome {
						fields = tc.Input.Data
					}
					var d diskUsage
					if len(fields) == 0 {
						return d, os.ErrNotExist
					}
					if len(fields) != 4 {
						t.Fatal("invalid disk fixture")
					}
					for i, dest := range []any{&d.TotalBytes, &d.UsedBytes, &d.FreeBytes, &d.Device} {
						if err := json.Unmarshal(fields[i], dest); err != nil {
							t.Fatal(err)
						}
					}
					return d, nil
				},
			}
			encoded, err := json.Marshal(readHostMetrics(src))
			if err != nil {
				t.Fatal(err)
			}
			var actual any
			if err := json.Unmarshal(encoded, &actual); err != nil {
				t.Fatal(err)
			}
			if !reflect.DeepEqual(actual, tc.Expected) {
				t.Fatalf("Go produced %s", encoded)
			}
			t.Logf("host-receipt %s %s", tc.Name, encoded)
		})
	}
}
