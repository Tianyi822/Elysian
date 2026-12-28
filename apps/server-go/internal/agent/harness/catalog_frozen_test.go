package harness

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"

	"elysian/server/internal/agent/harness/catalogfrozen"
	"elysian/server/internal/agent/harness/model"
	"elysian/server/internal/agent/harness/sessionstore"
	hstate "elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/harness/toolbridge"
	"elysian/server/internal/agent/hostexec"
	"elysian/server/internal/agent/kardia"
	"elysian/server/internal/agent/mcp"
	"elysian/server/internal/agent/tools"
	crontools "elysian/server/internal/agent/tools/cron"
	dbtools "elysian/server/internal/agent/tools/database"
	filetools "elysian/server/internal/agent/tools/files"
	firewalltools "elysian/server/internal/agent/tools/firewall"
	hosttools "elysian/server/internal/agent/tools/hostexec"
	logtools "elysian/server/internal/agent/tools/logs"
	paneltools "elysian/server/internal/agent/tools/panel"
	platformtools "elysian/server/internal/agent/tools/platform"
	securitytools "elysian/server/internal/agent/tools/security"
	webtools "elysian/server/internal/agent/tools/webfetch"
	websitetools "elysian/server/internal/agent/tools/websites"
	"elysian/server/internal/agent/webfetch"
	domaindb "elysian/server/internal/database"
	domainfiles "elysian/server/internal/files"
	"elysian/server/internal/platform"
	"elysian/server/internal/security"
)

var updateFrozenCatalog = flag.Bool("update", false, "update the reviewed live tool catalog")

func catalogTestBridgeSchemas(t *testing.T) []tools.PublicSchema {
	t.Helper()
	docker, _ := dockerCatalogBridge(t)
	files, err := domainfiles.NewAgentFacade(
		domainfiles.Deps{Available: true, Accounts: security.NewSystemAccounts()},
		domainfiles.AgentOptions{
			Authorize: func(ctx context.Context) error { return tools.ConsumeBackend(ctx, tools.DispatchID(ctx)) },
			ResolveRoot: func(context.Context, string, bool) (domainfiles.AgentRootAuthorization, error) {
				return domainfiles.AgentRootAuthorization{}, os.ErrPermission
			},
		},
	)
	if err != nil {
		t.Fatal(err)
	}
	bridge, err := toolbridge.NewWithPlugins(nil,
		securitytools.Plugin(securitytools.Deps{Facade: security.NewAgentFacade(security.Deps{Available: true})}, securitytools.Config{}),
		webtools.Plugin(webtools.Deps{Fetcher: webfetch.New(webfetch.Options{}), Authorize: func(context.Context) error { return os.ErrPermission }}),
		hosttools.Plugin(&hostexec.Service{}, func(context.Context) (*hostexec.Plan, *hostexec.Approval) { return nil, nil }),
		dbtools.Plugin(dbtools.Deps{Facade: &domaindb.AgentFacade{}}, dbtools.Config{}),
		filetools.Plugin(filetools.Deps{Facade: files}, filetools.Config{}),
		platformtools.Plugin(platformtools.Deps{Facade: platform.NewAgentFacade(platform.Deps{})}, platformtools.Config{}),
	)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = bridge.Close(context.Background()) })
	schemas := append(docker.Schemas(), bridge.Schemas()...)
	schemas = append(schemas, firewalltools.AgentSchemas()...)
	schemas = append(schemas, logtools.AgentSchemas()...)
	schemas = append(schemas, paneltools.AgentSchemas()...)
	schemas = append(schemas, websitetools.AgentSchemas()...)
	return append(schemas, crontools.AgentSchemas()...)
}

func currentBridgeSchemas(t *testing.T) map[string]tools.PublicSchema {
	t.Helper()
	schemas := make(map[string]tools.PublicSchema)
	for _, schema := range catalogTestBridgeSchemas(t) {
		if _, found := schemas[schema.Name]; found {
			t.Fatalf("内置工具重复登记 %s", schema.Name)
		}
		schemas[schema.Name] = schema
	}
	for _, name := range catalogfrozen.Names() {
		if _, ok := schemas[name]; !ok {
			t.Fatalf("production plugins did not register %s", name)
		}
	}
	return schemas
}

func frozenDefinition(schema tools.PublicSchema) catalogfrozen.Definition {
	return catalogfrozen.Definition{Digest: hstate.DigestJSON(schema), Schema: schema}
}

func frozenOperation(schema tools.PublicSchema, arguments string) Operation {
	parameters, _ := json.Marshal(schema.Parameters)
	return Operation{ArgumentsJSON: arguments, Capability: Capability{
		Name: schema.Name, Description: schema.Description, Source: "builtin", ReadOnly: schema.Metadata.ReadOnly,
		Metadata: schema.Metadata, Parameters: parameters, CatalogDigest: hstate.DigestJSON(schema),
	}}
}

func frozenCorruptions() map[string]func(*Operation) {
	return map[string]func(*Operation){
		"source":         func(o *Operation) { o.Capability.Source = "mcp-tool" },
		"tool":           func(o *Operation) { o.Capability.Name += "_different" },
		"digest":         func(o *Operation) { o.Capability.CatalogDigest = "invalid" },
		"read-only":      func(o *Operation) { o.Capability.ReadOnly = !o.Capability.ReadOnly },
		"description":    func(o *Operation) { o.Capability.Description += " different" },
		"metadata":       func(o *Operation) { o.Capability.Metadata.Action += " different" },
		"parameters":     func(o *Operation) { o.Capability.Parameters = json.RawMessage(`{"type":"object"}`) },
		"missing digest": func(o *Operation) { o.Capability.CatalogDigest = "" },
	}
}

func TestBuiltinCatalogRequiresExactCurrentDefinition(t *testing.T) {
	for _, schema := range catalogTestBridgeSchemas(t) {
		t.Run(schema.Name, func(t *testing.T) {
			op := frozenOperation(schema, "{}")
			if !catalogfrozen.MatchesCurrent(op, schema) {
				t.Fatal("当前定义不匹配")
			}
			for field, corrupt := range frozenCorruptions() {
				bad := op
				corrupt(&bad)
				if catalogfrozen.MatchesCurrent(bad, schema) {
					t.Errorf("接受了被修改的 %s", field)
				}
			}
			old := schema
			old.Metadata.Version = "0"
			if catalogfrozen.MatchesCurrent(frozenOperation(old, "{}"), schema) {
				t.Fatal("接受了旧版定义")
			}
		})
	}
}

func TestFrozenHandlerContract(t *testing.T) {
	ctx := context.Background()
	dockerBridge, router := dockerCatalogBridgeWithLifecycle(t)
	t.Cleanup(func() { _ = dockerBridge.Close(ctx) })
	dockerRuntime := dockerBridge.Runtime()

	backendAuthorize := func(ctx context.Context) error {
		return tools.ConsumeBackend(ctx, tools.DispatchID(ctx))
	}
	fileRoot, err := os.MkdirTemp("/opt", "agent-frozen-catalog-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(fileRoot) })
	rootIdentity, err := domainfiles.InspectAgentRoot(domainfiles.AgentRoot{Path: fileRoot, Writable: true})
	if err != nil {
		t.Fatal(err)
	}
	files, err := domainfiles.NewAgentFacade(
		domainfiles.Deps{Available: true, Accounts: security.NewSystemAccounts()},
		domainfiles.AgentOptions{
			Authorize: backendAuthorize,
			ResolveRoot: func(_ context.Context, root string, write bool) (domainfiles.AgentRootAuthorization, error) {
				if root != fileRoot || write && !rootIdentity.Writable {
					return domainfiles.AgentRootAuthorization{}, os.ErrPermission
				}
				return domainfiles.AgentRootAuthorization{Path: rootIdentity.Path, Writable: rootIdentity.Writable, Device: rootIdentity.Device, Inode: rootIdentity.Inode}, nil
			},
		},
	)
	if err != nil {
		t.Fatal(err)
	}
	otherRuntime, err := tools.NewManagedRuntime(ctx,
		filetools.Plugin(filetools.Deps{Facade: files}, filetools.Config{}),
		platformtools.Plugin(platformtools.Deps{Facade: platform.NewAgentFacade(platform.Deps{AgentAuthorize: backendAuthorize})}, platformtools.Config{}),
	)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = otherRuntime.Close(ctx) })

	runtimes := map[string]*tools.Runtime{}
	var entries []catalogfrozen.Definition
	for _, runtime := range []*tools.Runtime{dockerRuntime, otherRuntime} {
		for _, schema := range runtime.Schemas() {
			if schema.Metadata.Domain == "files" || schema.Name == "platform_sample" || schema.Name == "docker_container_inspect" || schema.Name == "docker_container_power" {
				runtimes[schema.Name] = runtime
				entries = append(entries, frozenDefinition(schema))
			}
		}
	}
	if len(entries) != 9 {
		t.Fatalf("当前工具执行用例不完整：%d", len(entries))
	}
	authorities := map[*tools.Runtime]*tools.Authority{}
	for _, runtime := range []*tools.Runtime{dockerRuntime, otherRuntime} {
		authority := tools.NewAuthority()
		if err := runtime.SetAuthority(authority); err != nil {
			t.Fatal(err)
		}
		authorities[runtime] = authority
	}
	for index, entry := range entries {
		entry := entry
		t.Run(entry.Schema.Name+"@"+entry.Digest[:12], func(t *testing.T) {
			runtime := runtimes[entry.Schema.Name]
			frozenSchema := entry.Schema
			arguments := frozenHandlerArguments(t, frozenSchema, fileRoot, entry.Digest)
			operation := frozenOperation(frozenSchema, arguments)
			var args map[string]any
			if err := json.Unmarshal([]byte(arguments), &args); err != nil {
				t.Fatal(err)
			}
			liveParameters, err := json.Marshal(frozenSchema.Parameters)
			if err != nil {
				t.Fatal(err)
			}
			if err := mcp.Validate(liveParameters, []byte(arguments)); err != nil {
				t.Fatalf("fixture is not accepted by the current dispatch descriptor: %v", err)
			}
			var verified atomic.Int32
			execute := func(suffix string, args map[string]any, op Operation) (any, error) {
				t.Helper()
				operationID := fmt.Sprintf("frozen-handler-%d%s", index, suffix)
				authorized, err := authorities[runtime].Authorize(ctx, tools.AuthorizationBinding{
					OperationID: operationID, DispatchID: operationID + "-dispatch", Tool: entry.Schema.Name,
					ArgumentsDigest: tools.ArgumentsDigest(args),
				}, op, func(context.Context) error {
					verified.Add(1)
					return nil
				})
				if err != nil {
					t.Fatal(err)
				}
				return runtime.Execute(authorized, entry.Schema.Name, args)
			}
			routesBefore := len(router.actions)
			value, callErr := execute("", args, operation)
			if verified.Load() < 3 {
				t.Fatalf("selected handler did not reach its backend authorization: verification count=%d err=%v", verified.Load(), callErr)
			}
			if callErr == nil && value == nil {
				t.Fatal("handler returned neither a result nor an error")
			}
			switch entry.Schema.Name {
			case "docker_container_inspect":
				if callErr != nil {
					t.Fatal(callErr)
				}
				encoded, err := json.Marshal(value)
				if err != nil {
					t.Fatal(err)
				}
				assertDockerInspectProjection(t, encoded, true)
				for _, explicit := range []bool{false, true} {
					args := map[string]any{"id": args["id"]}
					suffix := "-omitted"
					if explicit {
						args["detail"] = false
						suffix = "-false"
					}
					raw, _ := json.Marshal(args)
					summary, err := execute(suffix, args, frozenOperation(frozenSchema, string(raw)))
					if err != nil {
						t.Fatal(err)
					}
					encoded, err := json.Marshal(summary)
					if err != nil {
						t.Fatal(err)
					}
					assertDockerInspectProjection(t, encoded, false)
				}
			case "docker_container_power":
				routes := router.actions[routesBefore:]
				if len(routes) != 1 || routes[0] != args["action"] || callErr != nil {
					t.Fatalf("受管容器启停路由异常：%v %v", routes, callErr)
				}
			}
			if callErr != nil {
				t.Fatal(callErr)
			}
		})
	}
}

func frozenHandlerArguments(t *testing.T, schema tools.PublicSchema, fileRoot, digest string) string {
	t.Helper()
	raw := frozenFixtureArguments(t, schema)
	inspect := schema.Name == "docker_container_inspect"
	lifecycle := schema.Name == "docker_container_power"
	if !inspect && !lifecycle && schema.Metadata.Domain != "files" {
		return raw
	}
	var args map[string]any
	if err := json.Unmarshal([]byte(raw), &args); err != nil {
		t.Fatal(err)
	}
	switch {
	case inspect:
		args["detail"] = true
	case lifecycle:
		args["id"] = dockerCatalogManagedID
	default:
		prepareFrozenFileArguments(t, args, schema, fileRoot, digest)
	}
	encoded, err := json.Marshal(args)
	if err != nil {
		t.Fatal(err)
	}
	return string(encoded)
}

func prepareFrozenFileArguments(t *testing.T, args map[string]any, schema tools.PublicSchema, fileRoot, digest string) {
	t.Helper()
	name := "frozen-" + digest[:12] + ".txt"
	args["root"] = fileRoot
	switch schema.Metadata.Action {
	case "list":
		args["path"] = ""
	case "read":
		args["path"] = name
		if err := os.WriteFile(filepath.Join(fileRoot, name), []byte("frozen handler fixture"), 0o600); err != nil {
			t.Fatal(err)
		}
	case "write":
		args["path"] = name
		args["expected"] = "missing"
	case "copy", "move", "delete":
		args["path"] = name
		content := []byte("frozen handler fixture")
		if err := os.WriteFile(filepath.Join(fileRoot, name), content, 0o600); err != nil {
			t.Fatal(err)
		}
		sum := sha256.Sum256(content)
		args["expected"] = hex.EncodeToString(sum[:])
		if schema.Metadata.Action == "copy" || schema.Metadata.Action == "move" {
			args["target"] = "target-" + digest[:12] + ".txt"
		}
	}
}

func frozenFixtureArguments(t *testing.T, schema tools.PublicSchema) string {
	t.Helper()
	id := strings.Repeat("c", 64)
	values := map[string]string{
		"id": id, "action": "start", "name": "web", "requestId": strings.Repeat("a", 64),
		"image": "nginx:1.27@sha256:" + id, "resourceTier": "small", "networkScope": "container-net",
		"slug": "demo", "root": "/var/www/project", "path": "file.txt", "expectedDigest": "missing", "expected": "missing", "content": "text", "target": "copy.txt",
		"engine": "MySQL", "versionTag": "8.0",
	}
	args := map[string]any{}
	var required []string
	rawRequired, _ := json.Marshal(schema.Parameters["required"])
	if err := json.Unmarshal(rawRequired, &required); err != nil {
		t.Fatal(err)
	}
	for _, name := range required {
		value, ok := values[name]
		if !ok {
			t.Fatalf("missing fixture argument %s for %s", name, schema.Name)
		}
		args[name] = value
	}
	if schema.Name == "docker_container_exec" {
		args["argv"] = []string{"true"}
	}
	raw, _ := json.Marshal(args)
	return string(raw)
}

type advertisedCatalog struct {
	*toolbridge.Bridge
	schemas []tools.PublicSchema
}

func (b advertisedCatalog) Schemas() []tools.PublicSchema { return b.schemas }

func TestFrozenCatalogDispatchAndReplay(t *testing.T) {
	current := currentBridgeSchemas(t)
	for _, tc := range []struct {
		name        string
		version     string
		driftBefore bool
		lateDrift   bool
		wantCall    bool
	}{
		{name: "current", version: "6", wantCall: true},
		{name: "historical version 5", version: "5"},
		{name: "historical version 4", version: "4"},
		{name: "drift before approval", version: "6", driftBefore: true},
		{name: "selected descriptor drift", version: "6", lateDrift: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx := context.Background()
			live := current["docker_container_inspect"]
			frozen := live
			frozen.Metadata.Version = tc.version
			args := json.RawMessage(frozenFixtureArguments(t, frozen))
			op := frozenOperation(frozen, string(args))
			drifted := live
			drifted.Description += " unreviewed"
			registered := live
			if tc.driftBefore || tc.lateDrift {
				registered = drifted
			}
			var entered atomic.Int32
			plugin := &kardia.Plugin{Name: "catalog-drift-fixture", Inject: kardia.InjectMap{tools.ServiceName: nil},
				Apply: func(c *kardia.Context, _ any) (kardia.Disposable, error) {
					return nil, tools.RegisterAll(c, tools.Descriptor{
						Name: registered.Name, Description: registered.Description, Metadata: registered.Metadata,
						JSONParameters:    registered.Parameters,
						ValidateArguments: func(tools.Arguments) error { return nil },
						Handler: func(access *kardia.Context, _ tools.Arguments) (any, error) {
							entered.Add(1)
							return map[string]string{"version": registered.Metadata.Version}, nil
						},
					})
				},
			}
			var otherCalls atomic.Int32
			other := platform.NewAgentFacade(platform.Deps{AgentAuthorize: func(ctx context.Context) error {
				otherCalls.Add(1)
				return tools.ConsumeBackend(ctx, tools.DispatchID(ctx))
			}})
			bridge, err := toolbridge.NewWithPlugins(nil, plugin,
				platformtools.Plugin(platformtools.Deps{Facade: other}, platformtools.Config{}))
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = bridge.Close(ctx) })
			schemas := bridge.Schemas()
			advertised := append([]tools.PublicSchema(nil), schemas...)
			if tc.driftBefore {
				for i := range schemas {
					if schemas[i].Name == live.Name {
						schemas[i] = drifted
					}
				}
				advertised = append([]tools.PublicSchema(nil), schemas...)
			}
			if tc.lateDrift {
				for i := range advertised {
					if advertised[i].Name == live.Name {
						advertised[i] = live
					}
				}
			}
			s, _ := openRuntimeTestStore(t)
			run := createRuntimeTestRun(t, s, "frozen-catalog", runtimeStoreTestTime)
			otherOp := frozenOperation(current["platform_sample"], `{}`)
			snapshot := CapabilitySnapshot{
				Digest: "catalog-fixture", PermissionMode: PermissionFull,
				Tools: []Capability{op.Capability, otherOp.Capability},
			}
			run, err = s.change(ctx, run.ID, "start", func(tx sessionstore.Tx, r *Run) error {
				r.Status, r.DriverVersion, r.Snapshot = StateRunning, "v2", &snapshot
				return saveRun(ctx, tx, r)
			})
			if err != nil {
				t.Fatal(err)
			}
			m := &Manager{store: s, executions: map[string]*executionState{run.ID: {}}, deps: Deps{
				Now: s.now, NewID: hstate.RandomID, EnforceFrozenCatalog: true,
				Tools: advertisedCatalog{Bridge: bridge, schemas: advertised},
			}}
			bindFixtureToolHost(t, &m.deps)
			m.toolRuntime, m.toolAuthority = m.deps.Tools.Runtime(), m.deps.ToolAuthority
			a := &agentExecution{manager: m, run: run}
			proposal := model.ToolCall{ID: "fixed", Name: live.Name, Arguments: args}
			err = a.executeOperation(ctx, 0, proposal, args)
			if tc.wantCall {
				if err != nil || entered.Load() != 1 {
					t.Fatalf("frozen handler failed: entered=%d err=%v", entered.Load(), err)
				}
				// 之后即使工具已经更新，已完成的操作也只回放原回执。
				for i := range advertised {
					if advertised[i].Name == live.Name {
						advertised[i] = drifted
					}
				}
				replayErr := a.executeOperation(ctx, 0, proposal, args)
				if replayErr != nil || entered.Load() != 1 {
					t.Fatalf("completed call was not replayed from its receipt: entered=%d err=%v", entered.Load(), replayErr)
				}
			} else {
				runtimeErrorCode(t, err, catalogChangedCode)
				if entered.Load() != 0 || runtimeStoreCount(t, s, "approvals") != 0 {
					t.Fatal("rejected call entered a handler or requested approval")
				}
			}
			calls, err := m.Calls(ctx, run.ID, "", 10)
			if err != nil {
				t.Fatal(err)
			}
			if tc.lateDrift {
				if len(calls.Items) != 1 || calls.Items[0].Evidence == nil ||
					calls.Items[0].Evidence.Execution != "not-started" || calls.Items[0].Evidence.Changes != "none" {
					t.Fatalf("missing no-dispatch evidence: %+v", calls.Items)
				}
				saved, err := readOperation(ctx, s, calls.Items[0].OperationID)
				if err != nil || saved.Status != "completed" || saved.Task != nil {
					t.Fatalf("late rejection has a pending task: %+v %v", saved, err)
				}
			} else if !tc.wantCall && len(calls.Items) != 0 {
				t.Fatalf("preflight drift created a dispatch: %+v", calls.Items)
			}
			leases, err := m.ResourceLeases(ctx)
			if err != nil {
				t.Fatal(err)
			}
			for _, lease := range leases {
				if lease.State == "held" || lease.State == "unknown" {
					t.Fatalf("catalog rejection left a lease: %+v", lease)
				}
			}
			if !tc.wantCall {
				otherProposal := model.ToolCall{ID: "unrelated", Name: otherOp.Capability.Name, Arguments: json.RawMessage(otherOp.ArgumentsJSON)}
				if err := a.executeOperation(ctx, 1, otherProposal, otherProposal.Arguments); err != nil {
					t.Fatal(err)
				}
				if otherCalls.Load() != 1 {
					t.Fatalf("unrelated operation did not run: %d", otherCalls.Load())
				}
			}
		})
	}
}

func readFrozenFile(t *testing.T, name string, out any) {
	t.Helper()
	raw, err := os.ReadFile(filepath.Join("catalogfrozen", name))
	if err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(raw, out); err != nil {
		t.Fatal(err)
	}
}

func writeFrozenFile(t *testing.T, name string, value any) {
	t.Helper()
	raw, err := json.MarshalIndent(value, "", "  ")
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join("catalogfrozen", name), append(raw, '\n'), 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestCatalogFrozenCurrent(t *testing.T) {
	schemas := currentBridgeSchemas(t)
	if *updateFrozenCatalog {
		updateLiveDefinitions(t, schemas)
		return
	}
	for _, schema := range schemas {
		if err := catalogfrozen.ValidateCurrent(schema); err != nil {
			t.Errorf("%v. Review the definition and rerun TestCatalogFrozenCurrent with -update", err)
		}
	}
}

func updateLiveDefinitions(t *testing.T, schemas map[string]tools.PublicSchema) {
	t.Helper()
	var live map[string]catalogfrozen.Definition
	readFrozenFile(t, "live.json", &live)
	next, err := prepareFrozenCatalogUpdate(live, schemas)
	if err != nil {
		t.Fatal(err)
	}
	writeFrozenFile(t, "live.json", next)
}

func prepareFrozenCatalogUpdate(existing map[string]catalogfrozen.Definition, schemas map[string]tools.PublicSchema) (map[string]catalogfrozen.Definition, error) {
	next := make(map[string]catalogfrozen.Definition, len(schemas))
	for name, schema := range schemas {
		next[name] = frozenDefinition(schema)
		previous := existing[name]
		if previous.Digest == "" || previous.Digest == next[name].Digest {
			continue
		}
		if previous.Schema.Metadata.Version == schema.Metadata.Version {
			return nil, fmt.Errorf("%s 当前目录摘要变化但 Metadata.Version 仍为 %s；请回退目录或先经审查升级处理器版本，再运行 -update", name, schema.Metadata.Version)
		}
	}
	for name := range existing {
		if _, ok := schemas[name]; !ok {
			return nil, fmt.Errorf("%s 从当前工具目录消失；请先审查退役策略，不能由 -update 隐式删除", name)
		}
	}
	return next, nil
}

func TestCatalogFrozenUpdateRequiresHandlerVersionBump(t *testing.T) {
	previousSchema := tools.PublicSchema{Name: "docker_container_inspect", Description: "published", Parameters: map[string]any{"type": "object"}, Metadata: tools.Metadata{Version: "4", ReadOnly: true}}
	previous := map[string]catalogfrozen.Definition{previousSchema.Name: frozenDefinition(previousSchema)}
	changed := previousSchema
	changed.Description = "unreviewed description change"
	if _, err := prepareFrozenCatalogUpdate(previous, map[string]tools.PublicSchema{changed.Name: changed}); err == nil {
		t.Fatal("same-version catalog drift must not be accepted by -update")
	}
	changed.Metadata.Version = "5"
	next, err := prepareFrozenCatalogUpdate(previous, map[string]tools.PublicSchema{changed.Name: changed})
	if err != nil {
		t.Fatal(err)
	}
	if next[changed.Name].Digest != hstate.DigestJSON(changed) || len(next) != 1 {
		t.Fatalf("工具目录应只保留当前版本：%+v", next)
	}
}

func TestOldRunDiscoveryDoesNotExposeRetiredOrChangedBuiltins(t *testing.T) {
	current := currentBridgeSchemas(t)
	old := current["panel_update_history"]
	old.Metadata.Version = "2"
	removed := current["docker_context_view"]
	removed.Name = "docker_policy_view"
	file := current["file_list"]
	file.Parameters = map[string]any{"type": "object", "properties": map[string]any{"root": map[string]any{"type": "string", "enum": []string{"/srv/app"}}}}
	s := CapabilitySnapshot{Digest: "old-run", Tools: []Capability{
		frozenOperation(removed, "{}").Capability,
		frozenOperation(old, "{}").Capability,
		frozenOperation(file, "{}").Capability,
		frozenOperation(current["platform_sample"], "{}").Capability,
		{Name: "mcp_example", Source: "mcp-tool"},
	}}
	before := hstate.DigestJSON(s)
	m := &Manager{deps: Deps{Tools: &dockerSelectionTools{schemas: catalogTestBridgeSchemas(t)}, EnforceFrozenCatalog: true}}
	a := &agentExecution{manager: m, run: Run{Snapshot: &s, DriverVersion: "v2"}}
	visible, err := a.tools(t.Context())
	if err != nil || len(visible) != 2 || visible[0].Name != "platform_sample" || visible[1].Name != "mcp_example" {
		t.Fatalf("旧 Run 目录未正确过滤：%v %v", visible, err)
	}
	for _, c := range s.Tools[:3] {
		raw, _ := json.Marshal(map[string]string{"query": c.Name})
		res, err := searchTools(m.discoverable(s), raw)
		if err != nil || strings.Contains(string(res.Value), c.Name) {
			t.Errorf("仍能搜到 %s：%s %v", c.Name, res.Value, err)
		}
		runtimeErrorCode(t, m.checkBuiltinCatalog(Operation{Capability: c}), catalogChangedCode)
	}
	if hstate.DigestJSON(s) != before {
		t.Fatal("搜索改写了已保存的快照")
	}
}

func TestRetiredBatchRejectedBeforeDispatch(t *testing.T) {
	ctx := t.Context()
	for _, name := range []string{"docker_self_container", "docker_policy_view"} {
		t.Run(name, func(t *testing.T) {
			s, _ := openRuntimeTestStore(t)
			task := Task{ID: "task", RequestID: "old-request", Kind: "tool-batch", DriverVersion: "v1", CreatedAt: stamp(runtimeStoreTestTime), Steps: runtimeInput("old-request", name).Steps}
			run := Run{ID: "old-run", TaskID: task.ID, Status: StateQueued, CreatedAt: task.CreatedAt, Limits: DefaultLimits(), LastSeq: "0"}
			if err := s.create(ctx, task, run, fmt.Sprintf("{\"kind\":\"tool-batch\",\"steps\":[{\"tool\":%q,\"args\":{}}]}", name)); err != nil {
				t.Fatal(err)
			}
			b := &runtimeTestTools{}
			m := runtimeManager(t, b, func(d *Deps) { d.Store = s })
			got := runtimeFinished(t, m, run.ID)
			if got.Status != StateFailed || got.EndReason != catalogChangedCode || got.Error == nil || got.Error.Message != "工具已更新或停用，本次操作未执行，请重新发送指令" {
				t.Fatalf("旧批次未按目录变更结清：%s %s %+v", got.Status, got.EndReason, got.Error)
			}
			_, _, err := m.Submit(ctx, runtimeInput("new-request", name))
			runtimeErrorCode(t, err, "tool-denied")
			if b.count.Load() != 0 {
				t.Fatal("执行了已退役的批量查询")
			}
		})
	}
}

func TestWorkflowResumeNeverReplacesRetiredBuiltin(t *testing.T) {
	schemas := currentBridgeSchemas(t)
	old := schemas["docker_context_view"]
	old.Name = "docker_policy_view"
	invoker := &dockerSelectionTools{schemas: []tools.PublicSchema{old}}
	m, source, _ := agentManager(t, func(context.Context, model.Profile, model.Request) (model.Response, error) {
		return finalReply("不应调用模型"), nil
	}, func(d *Deps) { d.Tools = invoker })
	steps := workflowOneOperation(old.Name)
	steps[0].Input = workflowLiteral("{}")
	steps = append([]WorkflowStepDefinition{{ID: "confirm", Kind: "approval", Instruction: "确认执行查询", Input: workflowLiteral("{}"), OutputSchemaJSON: "{}", Next: "act"}}, steps...)
	w := workflowStepsTest(t, m, source, steps)
	w = workflowWait(t, m, w.ID, StateWaitingApproval)
	approval := waitingApproval(t, m, w.ActiveRunID)
	workflowIdle(t, m)
	m.mu.Lock()
	invoker.schemas = []tools.PublicSchema{schemas["docker_context_view"]}
	m.deps.EnforceFrozenCatalog = true
	m.mu.Unlock()
	m = reopenOperationManager(t, m)
	if _, err := m.Decide(t.Context(), approval.ID, "approved"); err != nil {
		t.Fatal(err)
	}
	settled := workflowAgentSettled(t, m, w.ID)
	runs := workflowAgentRuns(t, m, w.ID)
	if len(runs) != 2 || runs[1].EndReason != catalogChangedCode || invoker.count.Load() != 0 {
		t.Fatalf("工作流未按目录变更停止，状态=%s，步骤=%d，实际调用=%d，错误=%+v", settled.Status, len(runs), invoker.count.Load(), settled.Error)
	}
	if _, ok := dockerSnapshotTool(settled.Snapshot, old.Name); !ok {
		t.Fatal("恢复过程改写了原工作流快照")
	}
}

func TestAcceptedBuiltinTaskSurvivesToolUpgrade(t *testing.T) {
	ctx := t.Context()
	current := currentBridgeSchemas(t)["docker_image_pull"]
	old := current
	old.Metadata.Version = "1"
	ref := tools.TaskReference{Domain: old.Metadata.TaskDomain, ID: "already-accepted", RequestID: strings.Repeat("a", 64)}
	var done atomic.Bool
	invoker := &dockerSelectionTools{schemas: []tools.PublicSchema{old}}
	invoker.execute = func(context.Context, string) (any, error) {
		return tools.Submission{Task: ref, Value: map[string]string{"id": ref.ID}}, nil
	}
	m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, request model.Request) (model.Response, error) {
		if request.ToolChoice == "store_working_memory" {
			return memoryReply(request), nil
		}
		if done.Load() {
			return finalReply("任务已完成"), nil
		}
		reply := toolReply(old.Name)
		reply.ToolCalls[0].Arguments = json.RawMessage(fmt.Sprintf("{\"id\":\"nginx:1.28\",\"requestId\":%q}", ref.RequestID))
		return reply, nil
	}, func(d *Deps) {
		d.Tools, d.Catalog = invoker, &Extensions{MountRoot: "/srv"}
		d.InspectTask = func(_ context.Context, got tools.TaskReference) (tools.TaskStatus, error) {
			if got != ref {
				t.Errorf("原任务身份变化：%+v", got)
			}
			if !done.Load() {
				return tools.TaskStatus{State: "running"}, nil
			}
			return tools.TaskStatus{State: "succeeded", Terminal: true, Value: map[string]bool{"finished": true}}, nil
		}
	})
	run, _, err := m.CreateTask(ctx, session.ID, AgentInput{RequestID: "accepted-before-upgrade", Content: "拉取镜像", AuthorizationMode: AuthorizationOnDemand})
	if err != nil {
		t.Fatal(err)
	}
	approval := waitingApproval(t, m, run.ID)
	if _, err = m.DecideAccess(ctx, approval.ID, accessInput(approval, "once", "approve-pull")); err != nil {
		t.Fatal(err)
	}
	runtimeEventually(t, func() bool {
		r, err := m.Get(ctx, run.ID)
		if err == nil && hstate.Terminal(r.Status) {
			t.Fatalf("提交提前终止：%s %+v", r.EndReason, r.Error)
		}
		return err == nil && r.Status == StateWaitingTask
	})
	m.mu.Lock()
	invoker.schemas = []tools.PublicSchema{current}
	m.deps.EnforceFrozenCatalog = true
	m.mu.Unlock()
	m = reopenOperationManager(t, m)
	done.Store(true)
	got := runtimeFinished(t, m, run.ID)
	operations, err := m.Operations(ctx, run.ID)
	if err != nil || got.Status != StateSucceeded || invoker.count.Load() != 1 || len(operations) != 1 ||
		operations[0].Status != "completed" || operations[0].Capability.Metadata.Version != "1" ||
		operations[0].Task == nil || *operations[0].Task != ref {
		t.Fatalf("升级后未按原任务结清，状态=%s，执行=%d，操作=%d，错误=%+v %v", got.Status, invoker.count.Load(), len(operations), got.Error, err)
	}
}
