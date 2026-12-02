package app

import (
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"testing"
	"time"

	"elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/tools"
	"elysian/server/internal/auth"
	"elysian/server/internal/config"
	"elysian/server/internal/paths"
	"elysian/server/internal/seam"

	"github.com/go-chi/chi/v5"
)

type inventoryTool struct {
	Name           string `json:"name"`
	Version        string `json:"version,omitempty"`
	RegistryDigest string `json:"registryDigest"`
	AgentDigest    string `json:"agentDigest,omitempty"`
}

var inventoryTools []inventoryTool

// Only the archived fixture inspects registration. No tools or handlers are executed.
func inventoryCaptureTools(registered, visible []tools.PublicSchema) {
	digests := make(map[string]string)
	for _, schema := range visible {
		digests[schema.Name] = state.DigestJSON(schema)
		if os.Getenv("ELYSIAN_EXPORT_WEBSITE_CATALOG") == "1" &&
			(strings.HasPrefix(schema.Name, "website_") || schema.Name == "caddy_config_current") {
			raw, err := json.Marshal(schema)
			if err != nil {
				panic(err)
			}
			fmt.Printf("website-catalog %s\n", raw)
		}
	}
	for _, schema := range registered {
		inventoryTools = append(inventoryTools, inventoryTool{
			Name: schema.Name, Version: schema.Metadata.Version,
			RegistryDigest: state.DigestJSON(schema), AgentDigest: digests[schema.Name],
		})
	}
	sort.Slice(inventoryTools, func(i, j int) bool {
		return inventoryTools[i].Name < inventoryTools[j].Name
	})
}

func TestRustHTTPInventory(t *testing.T) {
	socketDir, err := os.MkdirTemp("", "ely-route-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(socketDir) })
	dockerSocket := filepath.Join(socketDir, "docker.sock")
	listener, err := net.Listen("unix", dockerSocket)
	if err != nil {
		t.Fatal(err)
	}
	server := &http.Server{Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		if strings.TrimPrefix(r.URL.Path, seam.EngineAPIPrefix) == "/version" {
			_, _ = w.Write([]byte(`{"ApiVersion":"1.44"}`))
			return
		}
		_, _ = w.Write([]byte("[]"))
	})}
	go func() { _ = server.Serve(listener) }()
	t.Cleanup(func() { _ = server.Close() })
	for _, mode := range []struct {
		label, bareMetal, docker string
		socket                   bool
		expectedMode             config.RuntimeMode
	}{
		{"local-demo", "0", "0", false, config.ModeLocalDemo},
		{"docker-without-engine", "0", "1", false, config.ModeDocker},
		{"docker-with-engine", "0", "1", true, config.ModeDocker},
		{"bare-metal-without-engine", "1", "0", false, config.ModeBareMetal},
		{"bare-metal-with-engine", "1", "0", true, config.ModeBareMetal},
	} {
		t.Run(mode.label, func(t *testing.T) {
			t.Setenv("ELYSIAN_BARE_METAL", mode.bareMetal)
			t.Setenv("ELYSIAN_DOCKER", mode.docker)
			cfg := config.Load()
			if cfg.Mode() != mode.expectedMode {
				t.Fatalf("expected %v, got %v", mode.expectedMode, cfg.Mode())
			}
			cfg.DockerSocket = filepath.Join(socketDir, "absent-docker.sock")
			if mode.socket {
				cfg.DockerSocket = dockerSocket
			}
			cfg.CaddySocket = filepath.Join(socketDir, "absent-caddy.sock")
			cfg.MountRoot = filepath.Join(socketDir, "mounts")
			inventoryTools = []inventoryTool{}
			entries := inventoryRoutes(t, cfg, mode.socket)
			writeInventory(t, "http-inventory "+mode.label, entries)
			if cfg.HostOpsAvailable() && len(inventoryTools) == 0 {
				t.Fatal("production harness tool bridge did not initialize")
			}
			writeInventory(t, "tool-inventory "+mode.label, inventoryTools)
		})
	}
	writeInventory(t, "schema-inventory harness", inventoryHarnessSchema(t))
}

func inventoryRoutes(t *testing.T, cfg *config.Config, hasEngine bool) []string {
	t.Helper()
	backend, err := newAssembly(cfg, nil, auth.Deps{Enabled: true})
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		if err := backend.Close(ctx); err != nil {
			t.Error(err)
		}
	}()
	routes, ok := backend.handler.(chi.Routes)
	if !ok {
		t.Fatal("inventory requires access to the archived chi router")
	}
	entries := make(map[string]bool)
	err = chi.Walk(routes, func(method, path string, _ http.Handler, _ ...func(http.Handler) http.Handler) error {
		entries[method+" "+path] = true
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	required := []string{
		"GET /api/health",
		"GET /api/agent/runtime",
	}
	if cfg.HostOpsAvailable() {
		required = append(required, "POST /api/terminals/sessions/kill")
	}
	if hasEngine {
		required = append(required, "GET /api/docker/containers")
	}
	for _, entry := range required {
		if !entries[entry] {
			t.Fatalf("production fixture did not register %s", entry)
		}
	}
	sorted := make([]string, 0, len(entries))
	for entry := range entries {
		sorted = append(sorted, entry)
	}
	sort.Strings(sorted)
	return sorted
}

func writeInventory(t *testing.T, label string, value any) {
	t.Helper()
	data, err := json.Marshal(value)
	if err != nil {
		t.Fatal(err)
	}
	fmt.Printf("%s %s\n", label, data)
}

type inventorySchema struct {
	Type string  `json:"type"`
	Name string  `json:"name"`
	SQL  *string `json:"sql"`
}

func inventoryHarnessSchema(t *testing.T) any {
	t.Helper()
	dsn := (&url.URL{Scheme: "file", Path: paths.Default.HarnessSqlite, RawQuery: "mode=ro"}).String()
	db, err := sql.Open("sqlite", dsn)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	var version int
	if err := db.QueryRow("PRAGMA user_version").Scan(&version); err != nil || version != 12 {
		t.Fatalf("expected schema v12, got %d: %v", version, err)
	}
	rows, err := db.Query("SELECT type, name, sql FROM sqlite_schema ORDER BY type, name")
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	var schema []inventorySchema
	for rows.Next() {
		var entry inventorySchema
		if err := rows.Scan(&entry.Type, &entry.Name, &entry.SQL); err != nil {
			t.Fatal(err)
		}
		schema = append(schema, entry)
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	return struct {
		Version int               `json:"version"`
		Objects []inventorySchema `json:"objects"`
	}{version, schema}
}
