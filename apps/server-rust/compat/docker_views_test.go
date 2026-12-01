package docker

import (
	"encoding/json"
	"fmt"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"testing"

	"elysian/server/internal/config"
)

func TestRustDockerViews(t *testing.T) {
	type reply struct {
		Status int             `json:"status"`
		Body   json.RawMessage `json:"body"`
		Repeat int             `json:"repeat"`
	}
	var cases []struct {
		Name      string           `json:"name"`
		Endpoint  string           `json:"endpoint"`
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
				item, ok := fixture.Responses[req.URL.RequestURI()]
				if !ok {
					switch req.URL.RequestURI() {
					case "/v1.41/version":
						item = reply{Status: 200, Body: json.RawMessage(`{"ApiVersion":"1.52"}`)}
					case "/v1.41/containers/json?all=1", "/v1.41/images/json":
						item = reply{Status: 200, Body: json.RawMessage(`[]`)}
					default:
						t.Errorf("unexpected Engine request %s", req.URL.RequestURI())
						item = reply{Status: 404, Body: json.RawMessage(`{}`)}
					}
				}
				w.Header().Set("Content-Type", "application/json")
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
				} else {
					_, _ = w.Write(item.Body)
				}
			})
			server := &http.Server{Handler: handler}
			t.Cleanup(func() { _ = server.Close() })
			go func() { _ = server.Serve(socket) }()
			stack, err := Assemble(Deps{Mode: config.ModeBareMetal, SocketPath: socketPath, MountRoot: "/srv/fixture",
				ReservedPorts: []int{22, 48100, 48101}})
			if err != nil {
				t.Fatal(err)
			}
			rec := httptest.NewRecorder()
			stack.Router.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, fixture.Endpoint, nil))
			result, err := json.Marshal(struct {
				Status int             `json:"status"`
				Body   json.RawMessage `json:"body"`
			}{rec.Code, json.RawMessage(rec.Body.Bytes())})
			if err != nil {
				t.Fatal(err)
			}
			fmt.Printf("docker-views-receipt %s %s\n", fixture.Name, result)
		})
	}
}
