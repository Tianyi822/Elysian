package tasklog

import (
	"os"
	"path/filepath"
	"reflect"
	"testing"
)

func TestReadPagePreservesRawLinesAcrossWindows(t *testing.T) {
	path := filepath.Join(t.TempDir(), "task.log")
	if err := os.WriteFile(path, []byte("a\r\nbc\nend"), 0o600); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name   string
		offset int64
		window int64
		want   Page
	}{
		{name: "window splits line", offset: 0, window: 4, want: Page{Lines: []string{"a\r\n", "b"}, Next: 4, Total: 9}},
		{name: "continue from split", offset: 4, window: 5, want: Page{Lines: []string{"c\n", "end"}, Next: 9, Total: 9}},
		{name: "offset beyond end", offset: 20, window: 4, want: Page{Lines: []string{}, Next: 9, Total: 9}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got, err := ReadPage(path, tc.offset, tc.window)
			if err != nil {
				t.Fatal(err)
			}
			if !reflect.DeepEqual(got, tc.want) {
				t.Fatalf("got %#v, want %#v", got, tc.want)
			}
		})
	}
}

func TestReadPageMissingFilePreservesOffset(t *testing.T) {
	got, err := ReadPage(filepath.Join(t.TempDir(), "missing.log"), 7, 16)
	if err != nil {
		t.Fatal(err)
	}
	if want := (Page{Lines: []string{}, Next: 7}); !reflect.DeepEqual(got, want) {
		t.Fatalf("got %#v, want %#v", got, want)
	}
}
