// 由 verify-go.sh 复制到冻结的 Go 基线临时目录。
package worker

import (
    "bytes"
    "encoding/hex"
    "encoding/json"
    "fmt"
    "os"
    "strings"
    "testing"
)

func TestRustWorkerCases(t *testing.T) {
    data, err := os.ReadFile("/fixtures/worker.json")
    if err != nil { t.Fatal(err) }
    var cases []struct { Name, Input, InputHex string; Padding int }
    if err := json.Unmarshal(data, &cases); err != nil { t.Fatal(err) }
    for _, tc := range cases {
        t.Run(tc.Name, func(t *testing.T) {
            input := []byte(tc.Input)
            if tc.InputHex != "" {
                input, err = hex.DecodeString(tc.InputHex)
                if err != nil { t.Fatal(err) }
            }
            if tc.Padding != 0 {
                input = bytes.Replace(input, []byte("\n"), []byte(strings.Repeat(" ", tc.Padding)+"\n"), 1)
            }
            var output, diagnostics bytes.Buffer
            code := 0
            if Serve(bytes.NewReader(input), &output, &diagnostics) != nil { code = 1 }
            receipt, err := json.Marshal(map[string]any{"exitCode":code,"stdout":output.String(),"stderr":diagnostics.String()})
            if err != nil { t.Fatal(err) }
            fmt.Printf("worker-receipt %s %s\n",tc.Name,receipt)
        })
    }
}
