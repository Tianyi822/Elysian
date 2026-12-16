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
	"sort"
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
	apptools "elysian/server/internal/agent/tools/containerapps"
	dbtools "elysian/server/internal/agent/tools/database"
	dockertools "elysian/server/internal/agent/tools/docker"
	filetools "elysian/server/internal/agent/tools/files"
	hosttools "elysian/server/internal/agent/tools/hostexec"
	platformtools "elysian/server/internal/agent/tools/platform"
	domainapps "elysian/server/internal/containerapps"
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
		hosttools.Plugin(&hostexec.Service{}, func(context.Context) (*hostexec.Plan, *hostexec.Approval) { return nil, nil }),
		apptools.Plugin(apptools.Deps{Facade: &domainapps.AgentFacade{}}, apptools.Config{MountRoot: t.TempDir()}),
		dbtools.Plugin(dbtools.Deps{Facade: &domaindb.AgentFacade{}}, dbtools.Config{}),
		filetools.Plugin(filetools.Deps{Facade: files}, filetools.Config{}),
		platformtools.Plugin(platformtools.Deps{Facade: platform.NewAgentFacade(platform.Deps{})}, platformtools.Config{}),
	)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = bridge.Close(context.Background()) })
	return append(docker.Schemas(), bridge.Schemas()...)
}

func governedBridgeSchemas(t *testing.T) map[string]tools.PublicSchema {
	t.Helper()
	schemas := make(map[string]tools.PublicSchema)
	for _, schema := range catalogTestBridgeSchemas(t) {
		if catalogfrozen.Governed(schema.Name) {
			schemas[schema.Name] = schema
		}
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
		"source":      func(o *Operation) { o.Capability.Source = "mcp-tool" },
		"tool":        func(o *Operation) { o.Capability.Name += "_different" },
		"digest":      func(o *Operation) { o.Capability.CatalogDigest = "invalid" },
		"read-only":   func(o *Operation) { o.Capability.ReadOnly = !o.Capability.ReadOnly },
		"description": func(o *Operation) { o.Capability.Description += " different" },
		"metadata":    func(o *Operation) { o.Capability.Metadata.Action += " different" },
		"parameters":  func(o *Operation) { o.Capability.Parameters = json.RawMessage(`{"type":"object"}`) },
		"arguments":   func(o *Operation) { o.ArgumentsJSON = `{"unapproved":true}` },
	}
}

func testFrozenFileTemplate(t *testing.T, schema, current tools.PublicSchema) {
	t.Helper()
	raw, _ := json.Marshal(schema)
	var previous tools.PublicSchema
	if err := json.Unmarshal(raw, &previous); err != nil {
		t.Fatal(err)
	}
	root := previous.Parameters["properties"].(map[string]any)["root"].(map[string]any)
	args := map[string]any{"root": "/var/www/project", "path": "file.txt"}
	for _, name := range previous.Parameters["required"].([]any) {
		key := name.(string)
		if args[key] == nil {
			args[key] = "value"
		}
	}
	argJSON, _ := json.Marshal(args)
	for _, enum := range [][]any{{"/var/www/project"}, {}, {"project"}, {"/var/www/./project"}, {5}, {"/var/www/other"}} {
		root["enum"] = enum
		op := frozenOperation(previous, string(argJSON))
		want := len(enum) == 1 && enum[0] == "/var/www/project"
		if catalogfrozen.Compatible(op, current, true) != want || catalogfrozen.Compatible(op, current, false) {
			t.Errorf("%s: unexpected compatibility for %v", schema.Name, enum)
		}
	}
}

func TestCatalogFrozenHistory(t *testing.T) {
	current := governedBridgeSchemas(t)
	var history, templates []catalogfrozen.Historical
	readFrozenFile(t, "history.json", &history)
	readFrozenFile(t, "file_templates.json", &templates)
	publishedDigests := map[string]string{
		"1b9e70c486daeafeb75d19719803d8d5502a51dee3500a0369ac1969aefc7245": "app_workspace_write",
		"f59413ad7291c894acf27a415f0d8ea527707c8cd826d9719599ce2b698406b4": "database_create",
		"8e0b592f02af1624166f62d7401463e083b1a399382c1c5d4cba4dfed84ba1ed": "database_discover",
		"1a2cf48d3e9d301cf2f07ef44bd80d687fe8d86d33f397e83d213fb979d5ada5": "docker_container_create_service",
		"30f09024e4f2d78ddaf5cf7299c374729a9485d6d83b02c075a9b7e714999788": "docker_container_create_service",
		"6aa66c573413ce94d4864fc1f12114b2f1c037997d119d2c4458beea3c011cc0": "docker_container_create_service",
		"a671a0c8172540471542c8e5dbc9b088b81432bc72481b9ebdfbd8f826b5a4c2": "docker_container_create_service",
		"e167fb4c84d978e8cd94f04309abd46a4c113313df2f44c25bd2b7fa2cddd49c": "docker_container_create_service",
		"f4f024ebe7c5beec4fae8bf0d9a28e32a599d1ed3d3584e360b825715dbdc7d2": "docker_container_create_service",
		"f771e7cedb7bc75e58275703cb0fb7a817ff9c4e4ae672e7d82007810ab27103": "docker_container_create_service",
		"1277d3010f7c8d86ebe3d2bb116d525df26db0d823781e4c802f371d95877225": "docker_container_exec",
		"4873f567271ffb0cb68902e3f1b682daba1d933a683afae3e308244b819b0fb6": "docker_container_exec",
		"c64f8eac2ab40c2590dddf6b2c7d47bc582dc24c24d3f7bf4408136ed94173de": "docker_container_exec",
		"2865cc833068ba44c8a7c35a28df373b948f5d0990a3c408fd9ca7ea8b36f264": "docker_container_inspect",
		"5cf1e7a0977d75da232092f8422f86fc9d7c75f529db333cdfec7fb8322ee1e3": "docker_container_inspect",
		"8e81df8a6b3ac10c61b5f35d65f3a1b4159e2ee69bf10c68aa7f6ced49253e95": "docker_container_inspect",
		"b8a05a5e121ddaaef4104062aaa76d4564becada94566b30c7e12f5e97590ed5": "docker_container_inspect",
		"ce53069755044dda026f2987e8d03965c4e189ebacf89912b2efda022df3f0c6": "docker_container_inspect",
		"41117d52d5cb5f14a4225904c2efea0b8d1e9ee701f37e799671e44ffe13acf1": "docker_container_logs",
		"64cc0c31a4c4903dcd5a5da5498f352e5f90ce2d889b103ed724dd84985c00fd": "docker_container_power",
		"329419161a7733a9500660d8d55d271b6eaa26ecb33464fae42e9a03b20cb7d6": "docker_container_remove",
		"6096db3cb1f64e622e2815a9789380fc5a639fdd2dc5f3c03e9e65c83dd32977": "docker_container_remove",
		"838becee6f6430b073c2fc37c511833ef5bd3856ecd025db096868bdef65494f": "docker_container_remove",
		"e0eb1e0cf4deff97ae5156a66c2879dc523b50e9d08ccd79594053b826a1d944": "docker_container_restart",
		"2c1e0059e1fc4f286ee7c83ea57c21b9e98e144af517b45513ad835b87f9ce6e": "docker_container_restart",
		"374a403ef3b948c3b3bad6815d0119fe1ccf6be8cb815f4816aac9d515b296d9": "docker_container_start",
		"0fedf991826c392b19386182f4d49388ef5982ea8e6e08c87ff97e150b0b5099": "docker_container_start",
		"c61c519d41652beb94a42f2cd11b37695cacf2ce41199587677c001e5f398bef": "docker_container_stop",
		"497f31c3ef0c226a1bff242f2a25dc03250394e7a60e9638de9b62e9605fdd83": "docker_container_stop",
		"392d76381a3d54ca87777c597141c56080d42a13c33be2cb03bb9939518b0488": "platform_sample",
	}
	publishedTemplates := map[string]string{
		"00056341921f26e308e4c39300289e760542e262dcb49271d745795babc90b85": "file_copy",
		"f4ce1015edeffd4c021ea192116b039a33fa48d4c0992a476f55d024af5782dc": "file_delete",
		"f3c02cd9e4927ba3c1ae16cfd22b3e82ada9f3909d0e197f443a26e98ad45da3": "file_list",
		"108e0513c88e063595e0d67a726d7a498623186575b8f7a8e65bcde02a7120fe": "file_move",
		"4219f924ca3dca1f63699505318f0980486a07aa1ed7318b6f8e53f2e36a4dbe": "file_read",
		"29c1b4fa824d30d4c6892cb0bd507f770e6869afb363c5a7c8cfe7cf2ec7d03b": "file_write",
	}
	if len(history) < len(publishedDigests) || len(templates) < len(publishedTemplates) {
		t.Fatal("initial historical coverage was reduced")
	}
	for _, entry := range history {
		schema := entry.Schema
		if publishedDigests[entry.Digest] == schema.Name {
			delete(publishedDigests, entry.Digest)
		}
		t.Run(schema.Name+"@"+entry.Digest[:12], func(t *testing.T) {
			live := current[schema.Name]
			op := frozenOperation(schema, frozenFixtureArguments(t, schema))
			if op.Capability.CatalogDigest != entry.Digest || !catalogfrozen.Compatible(op, live, true) {
				t.Fatal("published definition or handler version no longer matches")
			}
			for kind, corrupt := range frozenCorruptions() {
				bad := op
				corrupt(&bad)
				if catalogfrozen.Compatible(bad, live, true) {
					t.Errorf("tampered %s accepted", kind)
				}
			}
			live.Description += " 已审核文案"
			if catalogfrozen.ValidateCurrent(live) == nil || !catalogfrozen.Compatible(op, live, true) {
				t.Error("live drift and historical version checks were conflated")
			}
			live.Metadata.Version = "unreviewed"
			if catalogfrozen.Compatible(op, live, true) {
				t.Error("unreviewed handler version accepted")
			}
		})
	}
	if len(publishedDigests) > 0 {
		t.Fatalf("published digests removed: %v", publishedDigests)
	}
	for _, entry := range templates {
		if publishedTemplates[entry.Digest] == entry.Schema.Name {
			delete(publishedTemplates, entry.Digest)
		}
		testFrozenFileTemplate(t, entry.Schema, current[entry.Schema.Name])
	}
	if len(publishedTemplates) > 0 {
		t.Fatalf("published file templates removed: %v", publishedTemplates)
	}
}

func TestCurrentDescriptionChangeDoesNotBreakFrozenRuns(t *testing.T) {
	current := governedBridgeSchemas(t)
	var history []catalogfrozen.Historical
	readFrozenFile(t, "history.json", &history)
	var frozen tools.PublicSchema
	for _, entry := range history {
		if entry.Schema.Name == "docker_container_inspect" && entry.Schema.Metadata.Version == "4" {
			frozen = entry.Schema
			break
		}
	}
	if frozen.Name == "" {
		t.Fatal("docker_container_inspect v4 snapshot is missing")
	}
	operation := frozenOperation(frozen, frozenFixtureArguments(t, frozen))
	live := current[frozen.Name]
	live.Description += " reviewed description update"
	if catalogfrozen.Compatible(operation, live, true) != true {
		t.Fatal("current description changes must not invalidate a frozen operation")
	}
	if err := catalogfrozen.ValidateCurrent(live); err == nil {
		t.Fatal("current directory drift must still be reported independently")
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
	workspace := &domainapps.Registry{MountRoot: t.TempDir()}
	appFacade := domainapps.NewAgentFacade(domainapps.Handler{Registry: workspace}, backendAuthorize)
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
				if root != "/var/www/project" || write && !rootIdentity.Writable {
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
		apptools.Plugin(apptools.Deps{Facade: appFacade}, apptools.Config{MountRoot: t.TempDir()}),
		dbtools.Plugin(dbtools.Deps{}, dbtools.Config{}),
		filetools.Plugin(filetools.Deps{Facade: files}, filetools.Config{}),
		platformtools.Plugin(platformtools.Deps{Facade: platform.NewAgentFacade(platform.Deps{AgentAuthorize: backendAuthorize})}, platformtools.Config{}),
	)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = otherRuntime.Close(ctx) })

	runtimes := map[string]*tools.Runtime{
		"app_workspace_write": otherRuntime,
		"database_create":     otherRuntime,
		"database_discover":   otherRuntime,
		"platform_sample":     otherRuntime,
		"file_copy":           otherRuntime,
		"file_delete":         otherRuntime,
		"file_list":           otherRuntime,
		"file_move":           otherRuntime,
		"file_read":           otherRuntime,
		"file_write":          otherRuntime,
	}
	for _, schema := range dockerBridge.Schemas() {
		runtimes[schema.Name] = dockerRuntime
	}
	current := map[string]tools.PublicSchema{}
	for _, runtime := range []*tools.Runtime{dockerRuntime, otherRuntime} {
		for _, schema := range runtime.Schemas() {
			if catalogfrozen.Governed(schema.Name) {
				current[schema.Name] = schema
			}
		}
	}
	var history, templates []catalogfrozen.Historical
	readFrozenFile(t, "history.json", &history)
	readFrozenFile(t, "file_templates.json", &templates)
	entries := append(history, templates...)
	for _, name := range []string{"docker_container_inspect", "docker_container_start", "docker_container_stop", "docker_container_restart"} {
		entries = append(entries, catalogfrozen.Historical{Definition: frozenDefinition(current[name])})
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
			live, ok := current[entry.Schema.Name]
			if !ok || runtime == nil {
				t.Fatalf("missing current handler for %s", entry.Schema.Name)
			}
			frozenSchema := entry.Schema
			if entry.Schema.Metadata.Domain == "files" {
				frozenSchema = frozenFileTemplateSchema(t, entry.Schema)
			}
			arguments := frozenHandlerArguments(t, frozenSchema, fileRoot, entry.Digest)
			operation := frozenOperation(frozenSchema, arguments)
			if !matchesBuiltinCatalog(CapabilitySnapshot{}, operation, live, true) {
				t.Fatal("published snapshot is not compatible with the reviewed handler version")
			}
			var args map[string]any
			if err := json.Unmarshal([]byte(arguments), &args); err != nil {
				t.Fatal(err)
			}
			liveParameters, err := json.Marshal(live.Parameters)
			if err != nil {
				t.Fatal(err)
			}
			if err := mcp.Validate(liveParameters, []byte(arguments)); err != nil {
				t.Fatalf("historical fixture is not accepted by the current dispatch descriptor: %v", err)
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
				return runtime.Execute(tools.WithFrozenMetadata(authorized, entry.Schema.Metadata), entry.Schema.Name, args)
			}
			routesBefore := len(router.actions)
			value, callErr := execute("", args, operation)
			if entry.Schema.Name == "database_create" || entry.Schema.Name == "database_discover" {
				business, ok := tools.AsBusinessError(callErr)
				if !ok || business.Code != "database-retired" || !business.NotDispatched {
					t.Fatalf("retired database handler did not preserve its frozen receipt: value=%v err=%v", value, callErr)
				}
				return
			}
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
				version := frozenSchema.Metadata.Version
				encoded, err := json.Marshal(value)
				if err != nil {
					t.Fatal(err)
				}
				assertDockerInspectProjection(t, encoded, version == "5" || version == "6", version == "5")
				if version == "6" {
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
						assertDockerInspectProjection(t, encoded, false, false)
					}
				}
			case "docker_container_start", "docker_container_stop", "docker_container_restart":
				routes := router.actions[routesBefore:]
				if frozenSchema.Metadata.Version == "1" {
					business, ok := tools.AsBusinessError(callErr)
					if len(routes) != 0 || !ok || !business.NotDispatched {
						t.Fatalf("template-only lifecycle reached managed scope: routes=%v value=%v err=%v", routes, value, callErr)
					}
				} else {
					result, _ := value.(dockertools.ContainerSummary)
					if len(routes) != 1 || routes[0] != frozenSchema.Metadata.Action || callErr != nil || result.ID != args["id"] || result.Name != "managed-db" {
						t.Fatalf("managed lifecycle changed its route or receipt: routes=%v value=%v err=%v", routes, value, callErr)
					}
				}
			}
			if entry.Schema.Name == "platform_sample" && entry.Schema.Metadata.Version == "2" {
				encoded, err := json.Marshal(value)
				if err != nil {
					t.Fatal(err)
				}
				var sample map[string]any
				if err := json.Unmarshal(encoded, &sample); err != nil {
					t.Fatal(err)
				}
				for _, key := range []string{"rssMb", "rssSource", "systemTotalMb", "sampledAt"} {
					if _, ok := sample[key]; !ok {
						t.Errorf("Rust v2 handler projection is missing %s: %+v", key, sample)
					}
				}
				for _, key := range []string{"heapUsedMb", "heapTotalMb", "gcCount"} {
					if _, ok := sample[key]; ok {
						t.Errorf("Rust v2 handler projection exposed %s: %+v", key, sample)
					}
				}
			}
		})
	}
}

func frozenHandlerArguments(t *testing.T, schema tools.PublicSchema, fileRoot, digest string) string {
	t.Helper()
	raw := frozenFixtureArguments(t, schema)
	inspect := schema.Name == "docker_container_inspect" && (schema.Metadata.Version == "5" || schema.Metadata.Version == "6")
	lifecycle := schema.Name == "docker_container_start" || schema.Name == "docker_container_stop" || schema.Name == "docker_container_restart"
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
	args["root"] = "/var/www/project"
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

func frozenFileTemplateSchema(t *testing.T, template tools.PublicSchema) tools.PublicSchema {
	t.Helper()
	raw, err := json.Marshal(template)
	if err != nil {
		t.Fatal(err)
	}
	var frozen tools.PublicSchema
	if err := json.Unmarshal(raw, &frozen); err != nil {
		t.Fatal(err)
	}
	properties := frozen.Parameters["properties"].(map[string]any)
	root := properties["root"].(map[string]any)
	root["enum"] = []any{"/var/www/project"}
	return frozen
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

func TestDatabaseCreateNameParameterStatesFormatRule(t *testing.T) {
	schema := governedBridgeSchemas(t)["database_create"]
	raw, _ := json.Marshal(schema.Parameters)
	if !strings.Contains(string(raw), domaindb.SqlNameRule) {
		t.Fatal("database_create must advertise the logical database naming rule")
	}
}

type advertisedCatalog struct {
	*toolbridge.Bridge
	schemas []tools.PublicSchema
}

func (b advertisedCatalog) Schemas() []tools.PublicSchema { return b.schemas }

func TestFrozenCatalogDispatchAndReplay(t *testing.T) {
	current := governedBridgeSchemas(t)
	var history []catalogfrozen.Historical
	readFrozenFile(t, "history.json", &history)
	for _, tc := range []struct {
		name        string
		version     string
		driftBefore bool
		lateDrift   bool
		wantCall    bool
	}{
		{name: "current", version: "6", wantCall: true},
		{name: "historical version 5", version: "5", wantCall: true},
		{name: "historical version 4", version: "4", wantCall: true},
		{name: "drift before approval", version: "6", driftBefore: true},
		{name: "selected descriptor drift", version: "6", lateDrift: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx := context.Background()
			live := current["docker_container_inspect"]
			frozen := live
			if tc.version != live.Metadata.Version {
				for _, entry := range history {
					if entry.Schema.Name == live.Name && entry.Schema.Metadata.Version == tc.version {
						frozen = entry.Schema
					}
				}
			}
			if frozen.Metadata.Version != tc.version {
				t.Fatalf("missing frozen version %s", tc.version)
			}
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
							return map[string]string{"version": tools.FrozenMetadata(tools.Lifetime(access)).Version}, nil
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

func sortHistory(entries []catalogfrozen.Historical) {
	sort.Slice(entries, func(i, j int) bool {
		if entries[i].Schema.Name == entries[j].Schema.Name {
			return entries[i].Digest < entries[j].Digest
		}
		return entries[i].Schema.Name < entries[j].Schema.Name
	})
}

func TestCatalogFrozenCurrent(t *testing.T) {
	schemas := governedBridgeSchemas(t)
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
	var history []catalogfrozen.Historical
	readFrozenFile(t, "live.json", &live)
	readFrozenFile(t, "history.json", &history)
	next, history, err := prepareFrozenCatalogUpdate(live, history, schemas)
	if err != nil {
		t.Fatal(err)
	}
	writeFrozenFile(t, "history.json", history)
	writeFrozenFile(t, "live.json", next)
}

func prepareFrozenCatalogUpdate(existing map[string]catalogfrozen.Definition, history []catalogfrozen.Historical, schemas map[string]tools.PublicSchema) (map[string]catalogfrozen.Definition, []catalogfrozen.Historical, error) {
	next := make(map[string]catalogfrozen.Definition, len(schemas))
	known := make(map[string]bool, len(history))
	for _, entry := range history {
		known[entry.Schema.Name+"\x00"+entry.Digest] = true
	}
	for name, schema := range schemas {
		next[name] = frozenDefinition(schema)
		previous := existing[name]
		if previous.Digest == "" || previous.Digest == next[name].Digest || known[name+"\x00"+previous.Digest] {
			continue
		}
		if previous.Schema.Metadata.Version == schema.Metadata.Version {
			return nil, nil, fmt.Errorf("%s 当前目录摘要变化但 Metadata.Version 仍为 %s；请回退目录或先经审查升级处理器版本，再运行 -update", name, schema.Metadata.Version)
		}
		// New handler versions require an explicit compatibility review before
		// older snapshots can list the new version in AcceptedCurrent.
		history = append(history, catalogfrozen.Historical{
			Definition: previous, AcceptedCurrent: []string{previous.Schema.Metadata.Version},
		})
	}
	for name := range existing {
		if _, ok := schemas[name]; !ok {
			return nil, nil, fmt.Errorf("%s 从当前工具目录消失；请先审查退役策略，不能由 -update 隐式删除", name)
		}
	}
	sortHistory(history)
	return next, history, nil
}

func TestCatalogFrozenUpdateRequiresHandlerVersionBump(t *testing.T) {
	previousSchema := tools.PublicSchema{Name: "docker_container_inspect", Description: "published", Parameters: map[string]any{"type": "object"}, Metadata: tools.Metadata{Version: "4", ReadOnly: true}}
	previous := map[string]catalogfrozen.Definition{previousSchema.Name: frozenDefinition(previousSchema)}
	changed := previousSchema
	changed.Description = "unreviewed description change"
	if _, _, err := prepareFrozenCatalogUpdate(previous, nil, map[string]tools.PublicSchema{changed.Name: changed}); err == nil {
		t.Fatal("same-version catalog drift must not be accepted by -update")
	}
	changed.Metadata.Version = "5"
	next, history, err := prepareFrozenCatalogUpdate(previous, nil, map[string]tools.PublicSchema{changed.Name: changed})
	if err != nil {
		t.Fatal(err)
	}
	if next[changed.Name].Digest != hstate.DigestJSON(changed) || len(history) != 1 || history[0].Digest != previous[changed.Name].Digest || len(history[0].AcceptedCurrent) != 1 || history[0].AcceptedCurrent[0] != "4" {
		t.Fatalf("versioned update did not preserve the published definition for review: next=%+v history=%+v", next[changed.Name], history)
	}
}
