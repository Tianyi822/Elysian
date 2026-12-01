package files

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"os/exec"
	"os/user"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"elysian/server/internal/security"
	"github.com/go-chi/chi/v5"
	"golang.org/x/sys/unix"
)

func TestRustAgentFilesInterop(t *testing.T) {
	ctx := context.Background()
	root := filepath.Join(t.TempDir(), "work")
	seed := func() {
		t.Helper()
		if err := os.MkdirAll(filepath.Join(root, "folder"), 0750); err != nil {
			t.Fatal(err)
		}
		for name, data := range map[string]string{
			"readme.txt": "原始内容\n", ".env.local": "hidden", "shared.txt": "links",
			"acl.txt": "original",
			"binary":  "a\x00b", "invalid": "\xff", "long": strings.Repeat("a", (256<<10)+1),
		} {
			if err := os.WriteFile(filepath.Join(root, name), []byte(data), 0640); err != nil {
				t.Fatal(err)
			}
		}
		if err := os.Symlink("readme.txt", filepath.Join(root, "link")); err != nil {
			t.Fatal(err)
		}
		if err := os.Link(filepath.Join(root, "shared.txt"), filepath.Join(root, "twin.txt")); err != nil {
			t.Fatal(err)
		}
		acl := binary.LittleEndian.AppendUint32(nil, 2)
		for _, entry := range [][3]uint32{{1, 6, ^uint32(0)}, {2, 4, 1001}, {4, 0, ^uint32(0)}, {16, 4, ^uint32(0)}, {32, 0, ^uint32(0)}} {
			acl = binary.LittleEndian.AppendUint16(acl, uint16(entry[0]))
			acl = binary.LittleEndian.AppendUint16(acl, uint16(entry[1]))
			acl = binary.LittleEndian.AppendUint32(acl, entry[2])
		}
		if err := unix.Setxattr(filepath.Join(root, "acl.txt"), "system.posix_acl_access", acl, 0); err != nil {
			t.Fatal(err)
		}
	}
	seed()
	goFiles, err := NewAgentFacade(Deps{Available: true, Accounts: security.NewSystemAccounts()}, AgentOptions{
		Roots:     []AgentRoot{{Path: root, Writable: true}},
		Authorize: func(context.Context) error { return nil },
	})
	if err != nil {
		t.Fatal(err)
	}
	type receipt struct {
		Tool            string            `json:"tool"`
		Args            map[string]string `json:"args"`
		ArgumentsDigest string            `json:"arguments_digest"`
		Result          any               `json:"result,omitempty"`
		Error           string            `json:"error,omitempty"`
	}
	var receipts []receipt
	record := func(tool, path string, extra ...string) {
		t.Helper()
		args := map[string]string{"root": root, "path": path}
		for i := 0; i < len(extra); i += 2 {
			args[extra[i]] = extra[i+1]
		}
		var result any
		var err error
		switch tool {
		case "list":
			result, err = goFiles.List(ctx, root, path)
		case "read":
			result, err = goFiles.Read(ctx, root, path)
		case "write":
			result, err = goFiles.Write(ctx, root, path, args["content"], args["expected"])
		default:
			result, err = goFiles.Change(ctx, root, path, args["target"], args["expected"], tool)
		}
		encoded, encodeErr := json.Marshal(args)
		if encodeErr != nil {
			t.Fatal(encodeErr)
		}
		item := receipt{Tool: "file_" + tool, Args: args, ArgumentsDigest: fmt.Sprintf("%x", sha256.Sum256(encoded)), Result: result}
		if err != nil {
			item.Error = err.Error()
		}
		receipts = append(receipts, item)
	}
	version := func(text string) string { return fmt.Sprintf("%x", sha256.Sum256([]byte(text))) }
	const replacement = "新内容 <&>\u2028"
	before, after := version("原始内容\n"), version(replacement)
	record("list", ".")
	record("list", "folder")
	for _, path := range []string{"readme.txt", "missing", "../readme.txt", ".env.local", "link", "shared.txt", "folder", "binary", "invalid", "long"} {
		record("read", path)
	}
	record("write", "new.txt", "content", "", "expected", "missing")
	record("write", "new.txt", "content", "duplicate", "expected", "missing")
	record("write", "readme.txt", "content", "stale", "expected", "stale")
	record("write", "readme.txt", "content", replacement, "expected", before)
	record("read", "readme.txt")
	record("write", "acl.txt", "content", "changed", "expected", version("original"))
	record("read", "acl.txt")
	record("copy", "readme.txt", "target", "folder/copy.txt", "expected", after)
	record("copy", "readme.txt", "target", "folder/copy.txt", "expected", after)
	record("copy", "readme.txt", "target", ".env.new", "expected", after)
	record("move", "readme.txt", "target", "new.txt", "expected", after)
	record("move", "readme.txt", "target", "moved.txt", "expected", after)
	record("delete", "moved.txt", "expected", before)
	record("delete", "moved.txt", "expected", after)
	record("read", "moved.txt")
	record("read", "folder/copy.txt")

	fixture, err := json.Marshal(receipts)
	if err != nil {
		t.Fatal(err)
	}
	fixturePath := filepath.Join(filepath.Dir(root), "receipts.json")
	if err := os.WriteFile(fixturePath, fixture, 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.RemoveAll(root); err != nil {
		t.Fatal(err)
	}
	seed()
	cmd := exec.Command("/rust-files-test", "--ignored", "--exact", "tools::files::tests::frozen_go_agent_files_interop")
	cmd.Env = append(os.Environ(), "ELYSIAN_AGENT_FILE_RECEIPTS="+fixturePath)
	if output, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("Rust Agent file replay: %v\n%s", err, output)
	}
	t.Logf("compared %d Agent file receipts and filesystem facts", len(receipts))
}

func TestRustFilesInterop(t *testing.T) {
	root := t.TempDir()
	t.Setenv("HOME", root)
	project := filepath.Join(root, "work + 中文")
	directory := filepath.Join(project, "directory")
	protected := filepath.Join(root, ".ssh")
	destination := filepath.Join(root, "destination")
	other, err := os.MkdirTemp("/elysian-other", "file-interop-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(other) })
	reset := func() {
		t.Helper()
		for _, path := range []string{project, destination, other} {
			if err := os.RemoveAll(path); err != nil {
				t.Fatal(err)
			}
		}
		for _, path := range []string{directory, protected, destination, other} {
			if err := os.MkdirAll(path, 0750); err != nil {
				t.Fatal(err)
			}
		}
		for path, body := range map[string]string{
			filepath.Join(project, "README.txt"): "hello",
			filepath.Join(directory, "one.txt"):  "abc",
			filepath.Join(protected, "owned"):    "unchanged",
		} {
			if err := os.WriteFile(path, []byte(body), 0640); err != nil {
				t.Fatal(err)
			}
		}
		for name, target := range map[string]string{
			"relative": "directory", "broken": "missing", "loop": "loop",
			"device": "/dev/null", "ssh": protected,
		} {
			if err := os.Symlink(target, filepath.Join(project, name)); err != nil {
				t.Fatal(err)
			}
		}
		if err := os.Symlink("missing", filepath.Join(destination, "README.txt")); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink("one.txt", filepath.Join(directory, "link.txt")); err != nil {
			t.Fatal(err)
		}
		if err := os.Link(filepath.Join(directory, "one.txt"), filepath.Join(directory, "twin.txt")); err != nil {
			t.Fatal(err)
		}
		stamp := unix.NsecToTimespec(time.Date(2026, 10, 2, 6, 0, 0, 0, time.UTC).UnixNano())
		for _, tree := range []string{project, protected} {
			if err := filepath.Walk(tree, func(path string, _ os.FileInfo, err error) error {
				if err != nil {
					return err
				}
				return unix.UtimesNanoAt(unix.AT_FDCWD, path, []unix.Timespec{stamp, stamp}, unix.AT_SYMLINK_NOFOLLOW)
			}); err != nil {
				t.Fatal(err)
			}
		}
	}
	reset()
	current, err := user.Current()
	if err != nil {
		t.Fatal(err)
	}

	makeRouter := func(available bool) http.Handler {
		r := chi.NewRouter()
		r.Mount("/api/files", NewRouter(Deps{Available: available, Accounts: security.NewSystemAccounts()}))
		return r
	}
	ready, demo := makeRouter(true), makeRouter(false)
	type receipt struct {
		Method    string          `json:"method"`
		URI       string          `json:"uri"`
		Origin    string          `json:"origin"`
		Available bool            `json:"available"`
		Input     json.RawMessage `json:"input,omitempty"`
		Status    int             `json:"status"`
		Body      json.RawMessage `json:"body"`
	}
	var rows []receipt
	record := func(method, path, origin string, available bool, body json.RawMessage) {
		t.Helper()
		uri := "/api/files" + path
		req := httptest.NewRequest(method, "http://127.0.0.1:48101"+uri, strings.NewReader(string(body)))
		if len(body) != 0 {
			req.Header.Set("Content-Type", "application/json")
		}
		if origin != "" {
			req.Header.Set("Origin", origin)
		}
		res := httptest.NewRecorder()
		handler := ready
		if !available {
			handler = demo
		}
		handler.ServeHTTP(res, req)
		output := res.Body.Bytes()
		if path == "/compress" && res.Code == http.StatusOK {
			var object map[string]map[string]any
			if err := json.Unmarshal(output, &object); err != nil {
				t.Fatal(err)
			}
			delete(object["entry"], "modifiedAt")
			output, _ = json.Marshal(object)
		}
		rows = append(rows, receipt{method, uri, origin, available, body, res.Code, output})
	}
	for _, scenario := range []struct {
		method, path, origin string
		available            bool
	}{
		{"GET", "/entries?path=" + url.QueryEscape(project), "", true},
		{"GET", "/entries?path=" + url.QueryEscape(directory), "", true},
		{"GET", "/entries?path=" + url.QueryEscape(filepath.Join(project, "relative")), "", true},
		{"GET", "/entries?path=" + url.QueryEscape(filepath.Join(project, "README.txt")), "", true},
		{"GET", "/size?path=" + url.QueryEscape(project), "", true},
		{"GET", "/size?path=" + url.QueryEscape(filepath.Join(project, "README.txt")), "", true},
		{"GET", "/size?path=" + url.QueryEscape(filepath.Join(project, "device")), "", true},
		{"GET", "/size?path=" + url.QueryEscape(project+"/./directory"), "", true},
		{"GET", "/entries?path=", "", true},
		{"GET", "/entries", "", true},
		{"GET", "/search?keyword=%20%09%EF%BB%BF", "", true},
		{"DELETE", "/entries", "http://example.invalid:48101", true},
		{"DELETE", "/entries", "http://127.0.0.1:48101", true},
		{"GET", "/entries?path=/", "", false},
	} {
		record(scenario.method, scenario.path, scenario.origin, scenario.available, nil)
	}
	const origin = "http://127.0.0.1:48101"
	file := filepath.Join(project, "README.txt")
	post := func(path, origin string, fields map[string]any) {
		t.Helper()
		body, err := json.Marshal(fields)
		if err != nil {
			t.Fatal(err)
		}
		record("POST", path, origin, true, body)
	}
	rename := func(path, name string) { post("/rename", origin, map[string]any{"path": path, "newName": name}) }
	transfer := func(route, source, target string) {
		post(route, origin, map[string]any{"srcPath": source, "destDirPath": target})
	}
	chmod := func(path, mode, owner string, recursive bool) {
		post("/chmod", origin, map[string]any{"path": path, "mode": mode, "owner": owner, "recursive": recursive})
	}
	post("/rename", "http://example.invalid:48101", map[string]any{"path": file, "newName": "other"})
	transfer("/copy", file, destination)
	transfer("/copy", file, destination)
	transfer("/copy", directory, destination)
	transfer("/copy", project, directory)
	transfer("/copy", filepath.Join(project, "device"), destination)
	transfer("/move", file, project)
	transfer("/move", project, directory)
	transfer("/move", filepath.Join(destination, "README.txt 副本"), other)
	transfer("/move", filepath.Join(destination, "directory"), other)
	transfer("/move", filepath.Join(destination, "README.txt 副本 2"), project)
	for _, path := range []string{file, file, filepath.Join(project, "relative")} {
		post("/compress", origin, map[string]any{"path": path})
	}
	rename(file, "a/b")
	rename(file, "directory")
	rename(file, " README.txt ")
	rename(filepath.Join(project, "ssh", "owned"), "moved")
	rename(filepath.Join(project, "broken"), "renamed")
	rename(file, " 说明.txt ")
	chmod(file, "777", current.Username, false)
	chmod(filepath.Join(project, "说明.txt"), "648", current.Username, false)
	chmod(filepath.Join(project, "说明.txt"), "600", "elysian-fixture-does-not-exist", false)
	chmod(filepath.Join(project, "relative"), "750", current.Username, false)
	chmod(project, "750", current.Username, true)
	chmod(root, "777", current.Username, true)
	record("GET", "/entries?path="+url.QueryEscape(directory), "", true, nil)
	record("GET", "/entries?path="+url.QueryEscape(protected), "", true, nil)
	archive := filepath.Join(project, "README.txt.tar.gz")
	rawArchive, err := os.ReadFile(archive)
	if err != nil {
		t.Fatal(err)
	}
	gz, err := gzip.NewReader(bytes.NewReader(rawArchive))
	if err != nil {
		t.Fatal(err)
	}
	defer gz.Close()
	reader := tar.NewReader(gz)
	header, err := reader.Next()
	if err != nil || header.Name != "README.txt" || header.Mode != 0640 {
		t.Fatalf("Go archive header: %+v %v", header, err)
	}
	if body, err := io.ReadAll(reader); err != nil || string(body) != "hello" {
		t.Fatalf("Go archive content: %q %v", body, err)
	}
	reset()
	raw, err := json.Marshal(rows)
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(root, "receipts.json")
	if err := os.WriteFile(path, raw, 0600); err != nil {
		t.Fatal(err)
	}
	cmd := exec.Command("/rust-files-test", "--ignored", "--exact", "http::files::tests::frozen_go_file_interop")
	cmd.Env = append(os.Environ(), "ELYSIAN_FILES_RECEIPT="+path, "ELYSIAN_FILES_OTHER="+other)
	out, err := cmd.CombinedOutput()
	t.Logf("%s", out)
	if err != nil {
		t.Fatal(err)
	}
}

func TestRustDownloadsInterop(t *testing.T) {
	root := t.TempDir()
	manager := NewTransferManager(filepath.Join(root, "downloads"), security.NewSystemAccounts())
	t.Cleanup(func() { _ = manager.Close(context.Background()) })
	router := chi.NewRouter()
	router.Mount("/api/files", NewRouter(Deps{
		Available: true, Accounts: security.NewSystemAccounts(), Transfers: manager,
	}))
	folder := filepath.Join(root, "资料")
	if err := os.Mkdir(folder, 0750); err != nil {
		t.Fatal(err)
	}
	file := filepath.Join(folder, "一 + 二.bin")
	payload := []byte{0, 1, 2, 0xff, 0x7f, 0xa0}
	if err := os.WriteFile(file, payload, 0640); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(filepath.Base(file), filepath.Join(folder, "alias")); err != nil {
		t.Fatal(err)
	}
	call := func(method, uri, content, identity string) *httptest.ResponseRecorder {
		t.Helper()
		req := httptest.NewRequest(method, "http://127.0.0.1:48101/api/files"+uri, strings.NewReader(content))
		req.Header.Set("Cookie", "elysian_session="+identity)
		req.Header.Set("Content-Type", "application/json")
		req.Header.Set("Origin", "http://127.0.0.1:48101")
		res := httptest.NewRecorder()
		router.ServeHTTP(res, req)
		return res
	}
	type receipt struct {
		Path    string            `json:"path"`
		Name    string            `json:"name"`
		Headers map[string]string `json:"headers"`
		Body    []byte            `json:"body"`
	}
	var rows []receipt
	for _, path := range []string{file, folder} {
		input, _ := json.Marshal(map[string]string{"path": path})
		preparation := call("POST", "/downloads", string(input), "file-fixture")
		var ticket downloadResult
		if err := json.Unmarshal(preparation.Body.Bytes(), &ticket); err != nil || preparation.Code != 200 {
			t.Fatalf("Go preparation: %d %s %v", preparation.Code, preparation.Body, err)
		}
		uri := "/downloads/" + ticket.ID
		if wrong := call("GET", uri, "", "other"); wrong.Code != 404 {
			t.Fatalf("Go download crossed a session boundary: %d", wrong.Code)
		}
		res := call("GET", uri, "", "file-fixture")
		if res.Code != 200 || int64(res.Body.Len()) != ticket.SizeBytes {
			t.Fatalf("Go download: %d, %d bytes with ticket %+v", res.Code, res.Body.Len(), ticket)
		}
		if used := call("GET", uri, "", "file-fixture"); used.Code != 404 {
			t.Fatalf("Go ticket reused: %d", used.Code)
		}
		headers := map[string]string{}
		for _, key := range []string{"content-type", "content-disposition", "cache-control", "x-content-type-options"} {
			headers[key] = res.Header().Get(key)
		}
		rows = append(rows, receipt{path, ticket.Name, headers, res.Body.Bytes()})
	}
	path := filepath.Join(root, "download-receipts.json")
	raw, err := json.Marshal(rows)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, raw, 0600); err != nil {
		t.Fatal(err)
	}
	cmd := exec.Command("/rust-files-test", "--ignored", "--exact", "http::files::tests::frozen_go_download_interop")
	cmd.Env = append(os.Environ(), "ELYSIAN_DOWNLOAD_RECEIPT="+path)
	out, err := cmd.CombinedOutput()
	t.Logf("%s", out)
	if err != nil {
		t.Fatal(err)
	}
}

func TestRustUploadsInterop(t *testing.T) {
	root := t.TempDir()
	t.Setenv("HOME", root)
	manager := NewTransferManager(filepath.Join(root, "downloads"), security.NewSystemAccounts())
	t.Cleanup(func() { _ = manager.Close(context.Background()) })
	router := chi.NewRouter()
	router.Mount("/api/files", NewRouter(Deps{
		Available: true, Accounts: security.NewSystemAccounts(), Transfers: manager,
	}))
	dest := filepath.Join(root, "drop + 中文")
	if err := os.Mkdir(dest, 0750); err != nil {
		t.Fatal(err)
	}
	create, replace, short, empty := " 样本 +.bin ", "keep-mode", "short", "empty"
	stale := "changed"
	reset := func() {
		for _, name := range []string{create, empty} {
			if err := os.Remove(filepath.Join(dest, name)); err != nil && !os.IsNotExist(err) {
				t.Fatal(err)
			}
		}
		for _, name := range []string{replace, stale} {
			if err := os.WriteFile(filepath.Join(dest, name), []byte("original"), 0640); err != nil {
				t.Fatal(err)
			}
		}
	}
	reset()
	if err := os.Symlink("keep-mode", filepath.Join(dest, "link")); err != nil {
		t.Fatal(err)
	}
	type receipt struct {
		Method       string            `json:"method"`
		URI          string            `json:"uri"`
		Session      string            `json:"session"`
		Headers      map[string]string `json:"headers"`
		Input        []byte            `json:"input"`
		SaveToken    string            `json:"saveToken,omitempty"`
		UseToken     string            `json:"useToken,omitempty"`
		WithoutSize  bool              `json:"withoutSize"`
		ChangeTarget bool              `json:"changeTarget"`
		Status       int               `json:"status"`
		Body         json.RawMessage   `json:"body"`
	}
	var rows []receipt
	ids := make(map[string]string)
	call := func(row receipt) {
		t.Helper()
		req := httptest.NewRequest(row.Method, "http://127.0.0.1:48101/api/files"+row.URI, bytes.NewReader(row.Input))
		req.Header.Set("Cookie", "elysian_session="+row.Session)
		req.Header.Set("Origin", "http://127.0.0.1:48101")
		for key, value := range row.Headers {
			req.Header.Set(key, value)
		}
		if row.UseToken != "" {
			req.Header.Set("X-Elysian-Upload-Token", ids[row.UseToken])
		}
		if row.WithoutSize {
			req.ContentLength = -1
		}
		if row.ChangeTarget {
			if err := os.WriteFile(filepath.Join(dest, stale), []byte("edited outside"), 0640); err != nil {
				t.Fatal(err)
			}
		}
		res := httptest.NewRecorder()
		router.ServeHTTP(res, req)
		if res.Code != row.Status {
			t.Fatalf("frozen Go %s %s: got %d, want %d: %s", row.Method, row.URI, res.Code, row.Status, res.Body)
		}
		var output map[string]any
		if err := json.Unmarshal(res.Body.Bytes(), &output); err != nil {
			t.Fatal(err)
		}
		if row.SaveToken != "" && row.Status == 200 {
			ids[row.SaveToken] = output["token"].(string)
			delete(output, "token")
			delete(output, "expiresAt")
		}
		for _, key := range []string{"entry", "existing"} {
			if entry, ok := output[key].(map[string]any); ok {
				delete(entry, "modifiedAt")
			}
		}
		row.Body, _ = json.Marshal(output)
		rows = append(rows, row)
	}
	check := func(name string, size int64, save string, status int) {
		body, _ := json.Marshal(map[string]any{"dirPath": dest, "name": name, "sizeBytes": size})
		call(receipt{Method: "POST", URI: "/uploads/check", Session: "file-fixture",
			Headers: map[string]string{"Content-Type": "application/json"},
			Input:   body, SaveToken: save, Status: status})
	}
	put := func(name, token, session, overwrite string, data []byte, withoutSize, changeTarget bool, status int) {
		url := "/upload?dirPath=" + url.QueryEscape(dest) + "&name=" + url.QueryEscape(name)
		call(receipt{Method: "PUT", URI: url, Session: session, UseToken: token,
			Headers: map[string]string{"Content-Type": "application/octet-stream", "X-Elysian-Upload-Overwrite": overwrite},
			Input:   data, WithoutSize: withoutSize, ChangeTarget: changeTarget, Status: status})
	}
	data := []byte{0, 1, 2, 0xff, 7}
	check(create, int64(len(data)), "create", 200)
	put(create, "create", "other", "false", data, true, false, 409)
	put(create, "create", "file-fixture", "false", data, true, false, 200)
	put(create, "create", "file-fixture", "false", data, true, false, 409)
	check(replace, 3, "decision", 200)
	put(replace, "decision", "file-fixture", "false", []byte("new"), false, false, 409)
	check(replace, 3, "replace", 200)
	put(replace, "replace", "file-fixture", "true", []byte("new"), false, false, 200)
	check(short, 9, "short", 200)
	put(short, "short", "file-fixture", "false", data, true, false, 400)
	check(empty, 0, "empty", 200)
	put(empty, "empty", "file-fixture", "false", []byte{}, false, false, 200)
	check(stale, 3, "stale", 200)
	put(stale, "stale", "file-fixture", "true", []byte("new"), false, true, 409)
	check("link", 2, "", 400)
	check("../outside", 2, "", 400)
	check("large", (10<<30)+1, "", 400)
	reset()

	fixture := filepath.Join(root, "upload-receipts.json")
	raw, err := json.Marshal(rows)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(fixture, raw, 0600); err != nil {
		t.Fatal(err)
	}
	cmd := exec.Command("/rust-files-test", "--ignored", "--exact", "http::files::tests::frozen_go_upload_interop")
	cmd.Env = append(os.Environ(), "ELYSIAN_UPLOAD_RECEIPT="+fixture)
	out, err := cmd.CombinedOutput()
	t.Logf("%s", out)
	if err != nil {
		t.Fatal(err)
	}
}
