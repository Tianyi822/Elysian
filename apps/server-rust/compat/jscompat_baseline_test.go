package jscompat

import (
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math"
	"os"
	"strconv"
	"testing"
)

func TestRustJSCompatCases(t *testing.T) {
	body, err := os.ReadFile("/fixtures/jscompat.json")
	if err != nil {
		t.Fatal(err)
	}
	var cases []struct {
		Name string
		Kind string
		Hex  string
		Want json.RawMessage
	}
	if err := json.Unmarshal(body, &cases); err != nil {
		t.Fatal(err)
	}
	for _, entry := range cases {
		t.Run(entry.Name, func(t *testing.T) {
			var got any
			switch entry.Kind {
			case "utf16":
				bytes, err := hex.DecodeString(entry.Hex)
				if err != nil {
					t.Fatal(err)
				}
				got = UTF16Length(string(bytes))
			case "integer":
				bits, err := strconv.ParseUint(entry.Hex, 16, 64)
				if err != nil || len(entry.Hex) != 16 {
					t.Fatalf("invalid bit pattern %q", entry.Hex)
				}
				got = IsInteger(math.Float64frombits(bits))
			default:
				t.Fatalf("unknown case %q", entry.Kind)
			}
			encoded, err := json.Marshal(got)
			if err != nil || string(encoded) != string(entry.Want) {
				t.Fatalf("got %s, want %s: %v", encoded, entry.Want, err)
			}
			fmt.Printf("jscompat-receipt %s {\"value\":%s}\n", entry.Name, encoded)
		})
	}
}
