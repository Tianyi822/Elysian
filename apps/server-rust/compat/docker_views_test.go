package docker

import (
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"elysian/server/internal/config"
)

func TestRustDockerViews(t *testing.T) {
	type reply struct {
		Status      int             `json:"status"`
		Body        json.RawMessage `json:"body"`
		Repeat      int             `json:"repeat"`
		Text        string          `json:"text"`
		RequestBody json.RawMessage `json:"requestBody"`
	}
	var cases []struct {
		Name      string           `json:"name"`
		Endpoint  string           `json:"endpoint"`
		Method    string           `json:"method"`
		Body      json.RawMessage  `json:"body"`
		Responses map[string]reply `json:"responses"`
	}
	raw, err := os.ReadFile("/fixtures/docker-views.json")
	if err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(raw, &cases); err != nil {
		t.Fatal(err)
	}
	for _, fixture := range cases {
		t.Run(fixture.Name, func(t *testing.T) {
			socketPath := filepath.Join(t.TempDir(), "engine.sock")
			socket, err := net.Listen("unix", socketPath)
			if err != nil {
				t.Fatal(err)
			}
			handler := http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
				key := req.URL.RequestURI()
				if req.Method != http.MethodGet {
					key = req.Method + " " + key
				}
				item, ok := fixture.Responses[key]
				if !ok {
					switch key {
					case "/v1.41/version":
						item = reply{Status: 200, Body: json.RawMessage(`{"ApiVersion":"1.52"}`)}
					case "/v1.41/containers/json?all=1", "/v1.41/images/json":
						item = reply{Status: 200, Body: json.RawMessage(`[]`)}
					default:
						t.Errorf("unexpected Engine request %s", key)
						item = reply{Status: 404, Body: json.RawMessage(`{}`)}
					}
				}
				w.Header().Set("Content-Type", "application/json")
				if len(item.RequestBody) > 0 {
					var want, got any
					body, err := io.ReadAll(io.LimitReader(req.Body, 64<<10))
					if err != nil || json.Unmarshal(item.RequestBody, &want) != nil ||
						json.Unmarshal(body, &got) != nil || !reflect.DeepEqual(want, got) ||
						req.Header.Get("Content-Type") != "application/json" {
						t.Errorf("Engine request JSON differs for %s", key)
					}
				}
				w.WriteHeader(item.Status)
				if item.Repeat > 0 {
					rows := make([]json.RawMessage, item.Repeat)
					for i := range rows {
						rows[i] = item.Body
					}
					body, err := json.Marshal(rows)
					if err != nil {
						t.Error(err)
					}
					_, _ = w.Write(body)
				} else if item.Text != "" {
					_, _ = w.Write([]byte(item.Text))
				} else {
					_, _ = w.Write(item.Body)
				}
			})
			server := &http.Server{Handler: handler}
			t.Cleanup(func() { _ = server.Close() })
			go func() { _ = server.Serve(socket) }()
			stack, err := Assemble(Deps{Mode: config.ModeBareMetal, SocketPath: socketPath, MountRoot: "/srv/fixture",
				ReservedPorts: []int{22, 48100, 48101}, AgentOperationRoot: filepath.Join(t.TempDir(), "operations")})
			if err != nil {
				t.Fatal(err)
			}
			rec := httptest.NewRecorder()
			method := fixture.Method
			if method == "" {
				method = http.MethodGet
			}
			const origin = "http://127.0.0.1"
			req := httptest.NewRequest(method, origin+fixture.Endpoint, strings.NewReader(string(fixture.Body)))
			req.Header.Set("Origin", origin)
			req.Header.Set("Content-Type", "application/json")
			stack.Router.ServeHTTP(rec, req)
			body := json.RawMessage(rec.Body.Bytes())
			if len(body) == 0 {
				body = json.RawMessage("null")
			}
			result, err := json.Marshal(struct {
				Status int             `json:"status"`
				Body   json.RawMessage `json:"body"`
			}{rec.Code, body})
			if err != nil {
				t.Fatal(err)
			}
			fmt.Printf("docker-views-receipt %s %s\n", fixture.Name, result)
		})
	}
}
