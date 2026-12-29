package security

import "testing"

func TestSystemGroupIDs(t *testing.T) {
	for _, input := range []string{"", "-1", "12 nope", "4294967295", "4294967296"} {
		if _, err := parseGroupIDs(input); err == nil {
			t.Fatal(input)
		}
	}
	if groups, err := parseGroupIDs("1001 22 1002\n"); err != nil || len(groups) != 3 || groups[2] != 1002 {
		t.Fatal(groups, err)
	}
	if groups, err := SystemGroupIDs(t.Context(), "root"); err != nil || len(groups) == 0 || groups[0] != 0 {
		t.Fatal(groups, err)
	}
}
