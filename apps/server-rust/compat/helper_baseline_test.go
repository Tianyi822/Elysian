// Copied into a temporary checkout of the frozen Go baseline by verify-go.sh.
package platformhelper

import (
	"encoding/hex"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestRustHelperCases(t *testing.T) {
	data, err := os.ReadFile("/fixtures/helper.json")
	if err != nil {
		t.Fatal(err)
	}
	var cases []struct {
		Name     string
		Args     []string
		Files    map[string]string
		FilesHex map[string]string
		Outputs  []string
	}
	if err := json.Unmarshal(data, &cases); err != nil {
		t.Fatal(err)
	}
	for _, tc := range cases {
		root := t.TempDir()
		for name, text := range tc.Files {
			if err := os.WriteFile(filepath.Join(root, name), []byte(text), 0600); err != nil {
				t.Fatal(err)
			}
		}
		for name, encoded := range tc.FilesHex {
			body, err := hex.DecodeString(encoded)
			if err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(root, name), body, 0600); err != nil {
				t.Fatal(err)
			}
		}
		args := make([]string, len(tc.Args))
		for i, arg := range tc.Args {
			args[i] = strings.ReplaceAll(arg, "{root}", root)
		}
		stdout, failure := Run(args)
		stderr, code := "", 0
		if failure != nil {
			stdout, stderr, code = "", failure.Error()+"\n", 1
		}
		files := map[string]any{}
		for _, name := range tc.Outputs {
			body, err := os.ReadFile(filepath.Join(root, name))
			if os.IsNotExist(err) {
				files[name] = nil
			} else if err != nil {
				t.Fatal(err)
			} else {
				files[name] = string(body)
			}
		}
		receipt, err := json.Marshal(map[string]any{
			"exitCode": code, "stdout": strings.ReplaceAll(stdout, root, "{root}"),
			"stderr": strings.ReplaceAll(stderr, root, "{root}"), "files": files,
		})
		if err != nil {
			t.Fatal(err)
		}
		t.Logf("helper-receipt %s %s", tc.Name, receipt)
	}
}
