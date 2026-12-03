package state

import (
	"encoding/json"
	"fmt"
	"testing"
)

func TestRustResourceRuleDocuments(t *testing.T) {
	const identity = `{"id":"fixture-rule","revision":2,"createdAt":"2026-11-01T00:00:00Z","name":"<fixture> &\u2028name","enabled":true,"complete":true,`
	for _, selector := range []string{
		`"selector":{"source":"mcp-tool","ref":{"id":"fixture-tool","revision":1},"originalName":"sample","catalogDigest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},`,
		`"selector":{"source":"script","ref":{"id":"fixture-tool","revision":1}},`,
	} {
		var rule ResourceRule
		if err := json.Unmarshal([]byte(identity+selector+`"mappings":[{"kind":"fixture","authority":"local","access":"read","pointer":"/a~1b/~0/0"},{"kind":"filesystem","authority":"local","access":"write","subtree":true,"literal":"/fixture"}]}`), &rule); err != nil {
			t.Fatal(err)
		}
		rule.Digest = DigestJSON(rule)
		document, err := json.Marshal(rule)
		if err != nil {
			t.Fatal(err)
		}
		fmt.Println(string(document))
	}
}
