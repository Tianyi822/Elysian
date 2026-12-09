package harness

import (
	"context"
	"encoding/json"
	"fmt"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"testing"

	"elysian/server/internal/agent/harness/model"
	hstate "elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/harness/toolbridge"
	"elysian/server/internal/agent/tools"
	dockertools "elysian/server/internal/agent/tools/docker"
	"elysian/server/internal/config"
	"elysian/server/internal/contract"
	domaindocker "elysian/server/internal/docker"
	"elysian/server/internal/seam"
)

const dockerCatalogMountSource = "/srv/secret-mount"
const dockerCatalogManagedID = "dbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdbdb"

type dockerCatalogViews struct {
	images        atomic.Int32
	containerRows []contract.Container
	imageRows     []contract.ContainerImage
}

func (v *dockerCatalogViews) ListImages(context.Context) ([]contract.ContainerImage, error) {
	v.images.Add(1)
	if v.imageRows != nil {
		return v.imageRows, nil
	}
	return []contract.ContainerImage{{ID: strings.Repeat("a", 64), Name: "local-nginx", Tag: "1.27", SizeMB: 192}}, nil
}
func (v *dockerCatalogViews) ListContainers(context.Context) ([]contract.Container, error) {
	return v.containerRows, nil
}
func (*dockerCatalogViews) Policy() seam.DockerPolicy { return seam.DockerPolicy{} }
func (*dockerCatalogViews) SelfContainerID() string   { return "" }

func dockerCatalogBridge(t *testing.T, configure ...func(*domaindocker.AgentFacade)) (*toolbridge.Bridge, *dockerCatalogViews) {
	t.Helper()
	views := &dockerCatalogViews{}
	// Unix socket paths are limited to 108 bytes on Linux; subtest names exceed it.
	root, err := os.MkdirTemp("", "ely-docker-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(root) })
	socket := filepath.Join(root, "docker.sock")
	listener, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatal(err)
	}
	server := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch strings.TrimPrefix(r.URL.Path, seam.EngineAPIPrefix) {
		case "/version":
			_, _ = w.Write([]byte(`{"ApiVersion":"1.44"}`))
		case "/containers/json":
			hostname, _ := os.Hostname()
			if len(hostname) == 12 {
				_ = json.NewEncoder(w).Encode([]map[string]string{{"Id": hostname + strings.Repeat("0", 52)}})
			} else {
				_, _ = w.Write([]byte(`[]`))
			}
		case "/images/json":
			_ = json.NewEncoder(w).Encode([]any{map[string]any{"Id": "sha256:" + strings.Repeat("a", 64), "Size": 1024, "Created": 1, "RepoTags": []string{"mysql:8.4", "local-nginx:1.27"}, "RepoDigests": []string{"mysql@sha256:" + strings.Repeat("a", 64)}}})
		case "/containers/" + strings.Repeat("c", 64) + "/json":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"Id": strings.Repeat("c", 64), "Name": "/local-web", "Image": "sha256:" + strings.Repeat("a", 64), "Created": "2026-10-29T00:00:00Z",
				"Path": "/private/program-path/nginx", "Args": []string{"-g", "secret-command"},
				"State": map[string]any{"Status": "running", "StartedAt": "2026-10-29T01:00:00Z", "ExitCode": 0, "OOMKilled": false, "Health": map[string]string{"Status": "healthy"}},
				"Config": map[string]any{"Image": "local-nginx:1.27", "Env": []string{"TOKEN=secret-token"}, "Labels": map[string]string{
					"com.docker.compose.project": "local-project", "com.docker.compose.service": "web", "com.docker.compose.private": "secret-label",
				}},
				"HostConfig": map[string]any{
					"NetworkMode": "bridge", "Memory": 536870912, "NanoCpus": 1000000000, "CpuQuota": 100000, "CpuPeriod": 100000, "PidsLimit": 128,
					"RestartPolicy": map[string]any{"Name": "on-failure", "MaximumRetryCount": 3},
				},
				"NetworkSettings": map[string]any{"Networks": map[string]any{
					"bridge":   map[string]string{"NetworkID": "bridge-id", "IPAddress": "172.18.0.2", "GlobalIPv6Address": "fd00::2"},
					"isolated": map[string]string{},
				}},
				"Mounts": []any{
					map[string]any{"Type": "volume", "Name": "local-data", "Destination": "/data", "Source": dockerCatalogMountSource, "RW": true},
					map[string]any{"Type": "bind", "Destination": "/config", "Source": dockerCatalogMountSource, "RW": false},
				},
			})
		case "/containers/" + dockerCatalogManagedID + "/json":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"Id": dockerCatalogManagedID, "Name": "/managed-db", "Image": "sha256:" + strings.Repeat("a", 64), "Created": "2026-10-29T00:00:00Z",
				"State": map[string]string{"Status": "running"}, "Config": map[string]any{"Labels": map[string]string{"elysian.database": "true"}},
				"HostConfig": map[string]any{}, "Mounts": []any{},
			})
		case "/images/" + strings.Repeat("a", 64) + "/json", "/images/sha256:" + strings.Repeat("a", 64) + "/json":
			_ = json.NewEncoder(w).Encode(map[string]any{"Id": "sha256:" + strings.Repeat("a", 64), "Size": 192 * 1024 * 1024, "Created": "2026-10-29T00:00:00Z", "RepoTags": []string{"local-nginx:1.27", "mysql:8.4"}, "RepoDigests": []string{"local-nginx@sha256:" + strings.Repeat("a", 64)}, "Config": map[string]any{"Env": []string{"TOKEN=secret-token"}}})
		default:
			// 真实 Engine 的错误响应也是 JSON 正文；纯文本 404 会让域层报
			// 「响应不是有效 JSON」，而不是它自己的 404 业务错误。
			w.WriteHeader(http.StatusNotFound)
			_, _ = w.Write([]byte(`{"message":"No such object"}`))
		}
	}))
	_ = server.Listener.Close()
	server.Listener = listener
	server.Start()
	t.Cleanup(server.Close)
	stack, err := domaindocker.Assemble(domaindocker.Deps{Mode: config.ModeBareMetal, SocketPath: socket, AgentOperationRoot: filepath.Join(root, "operations"), AgentAuthorize: func(ctx context.Context) error { return tools.ConsumeBackend(ctx, tools.DispatchID(ctx)) }})
	if err != nil || !stack.Ready {
		t.Fatalf("fake Engine unavailable: %v", err)
	}
	t.Cleanup(func() {
		if err := stack.Agent.Close(context.Background()); err != nil {
			t.Error(err)
		}
	})
	for _, change := range configure {
		change(stack.Agent)
	}
	bridge, err := toolbridge.NewWithPlugins(views, dockertools.Plugin(dockertools.Deps{Views: views, Agent: stack.Agent}, dockertools.Config{ListLookahead: true}))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := bridge.Close(context.Background()); err != nil {
			t.Error(err)
		}
	})
	return bridge, views
}

type frozenLifecycleRouter struct{ actions []string }

func (r *frozenLifecycleRouter) Registered(_ context.Context, id string) (bool, error) {
	return id == dockerCatalogManagedID, nil
}

func (r *frozenLifecycleRouter) Lifecycle(_ context.Context, id, action string) (bool, error) {
	if id != dockerCatalogManagedID {
		return false, nil
	}
	r.actions = append(r.actions, action)
	return true, nil
}

func dockerCatalogBridgeWithLifecycle(t *testing.T) (*toolbridge.Bridge, *frozenLifecycleRouter) {
	t.Helper()
	router := &frozenLifecycleRouter{}
	bridge, _ := dockerCatalogBridge(t, func(agent *domaindocker.AgentFacade) { agent.SetDatabaseContainers(router) })
	return bridge, router
}

func saveOldDockerSelection(t *testing.T, m *Manager, session Session) Environment {
	t.Helper()
	ctx := context.Background()
	env, err := m.GetEnvironment(ctx, session.ID)
	if err != nil {
		t.Fatal(err)
	}
	env.Tools = []string{"docker_image_pull_get", "docker_image_pull_logs", "docker_image_pull_cancel", "docker_container_start", "docker_container_stop", "docker_container_restart"}
	env, err = m.PutEnvironment(ctx, session.ID, env.Revision, env)
	if err != nil {
		t.Fatal(err)
	}
	return env
}

func dockerSnapshotTool(snapshot CapabilitySnapshot, name string) (Capability, bool) {
	for _, capability := range snapshot.Tools {
		if capability.Name == name {
			return capability, true
		}
	}
	return Capability{}, false
}

func TestDockerInspectMissingContainerContinuesRunWithReason(t *testing.T) {
	bridge, _ := dockerCatalogBridge(t)
	missing := strings.Repeat("d", 64)
	var step atomic.Int32
	var lastRequest atomic.Value
	m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, r model.Request) (model.Response, error) {
		if r.ToolChoice == "store_working_memory" {
			return memoryReply(r), nil
		}
		switch step.Add(1) {
		case 1:
			return searchReply("docker_container_inspect"), nil
		case 2:
			reply := toolReply("docker_container_inspect")
			reply.ToolCalls[0].Arguments = json.RawMessage(`{"id":"` + missing + `"}`)
			return reply, nil
		default:
			lastRequest.Store(r)
			return finalReply("done"), nil
		}
	}, func(d *Deps) { d.Tools = bridge })
	run := submitAgentTest(t, m, session, "docker-inspect-missing", "查看这个容器")
	finished := runtimeFinished(t, m, run.ID)
	if finished.Status != StateSucceeded {
		t.Fatalf("只读 inspect 查无此容器不应终止整轮运行：%+v", finished)
	}
	raw, _ := json.Marshal(lastRequest.Load())
	if !strings.Contains(string(raw), "容器不存在") {
		t.Fatalf("模型必须收到查无此容器的原因才能改判，实际下一轮请求：%s", raw)
	}
}

func TestDockerNewRunsRefreshCatalogWithoutChangingSavedEnvironmentOrOldSnapshots(t *testing.T) {
	bridge, _ := dockerCatalogBridge(t)
	m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, r model.Request) (model.Response, error) {
		if r.ToolChoice == "store_working_memory" {
			return memoryReply(r), nil
		}
		if !strings.Contains(r.Messages[0].Content, "按精确工具名 docker_image_pull 搜索") {
			t.Error("普通聊天缺少镜像拉取工具发现提示")
		}
		return finalReply("done"), nil
	}, func(d *Deps) { d.Tools = bridge })
	ctx := context.Background()
	oldEnv := saveOldDockerSelection(t, m, session)
	oldSnapshot, err := m.snapshot(ctx, oldEnv)
	if err != nil {
		t.Fatal(err)
	}
	if _, ok := dockerSnapshotTool(oldSnapshot, "docker_images_list"); ok {
		t.Fatal("legacy snapshot unexpectedly expanded")
	}
	oldBytes, _ := json.Marshal(oldSnapshot)
	retired := []string{"docker_container_start", "docker_container_stop", "docker_container_restart"}
	catalog, err := m.ToolCatalog(ctx, session.ID, "docker", nil)
	if err != nil {
		t.Fatal(err)
	}
	powerSelected := false
	for _, entry := range catalog.Items {
		if contains(retired, entry.Name) {
			t.Errorf("目录仍含退役工具 %s", entry.Name)
		}
		powerSelected = powerSelected || (entry.Name == "docker_container_power" && entry.Selected)
	}
	if !powerSelected {
		t.Fatal("目录未选择生命周期承接工具")
	}
	runtimeSchemas := map[string]tools.PublicSchema{}
	for _, schema := range bridge.Runtime().Schemas() {
		runtimeSchemas[schema.Name] = schema
	}
	first := submitAgentTest(t, m, session, "docker-new", "列出镜像")
	if run := runtimeFinished(t, m, first.ID); run.Status != StateSucceeded {
		t.Fatalf("new run: %+v", run)
	}
	continued, _, err := m.ContinueTask(ctx, first.TaskID, AgentInput{RequestID: "docker-continue", Content: "再看一次"})
	if err != nil {
		t.Fatal(err)
	}
	if run := runtimeFinished(t, m, continued.ID); run.Status != StateSucceeded {
		t.Fatalf("continued run: %+v", run)
	}
	messages, err := m.Messages(ctx, session.ID, "", 100)
	if err != nil {
		t.Fatal(err)
	}
	var lastUser string
	for _, message := range messages.Items {
		if message.Role == "user" {
			lastUser = message.ID
		}
	}
	edited, _, err := m.ContinueTask(ctx, first.TaskID, AgentInput{RequestID: "docker-edit", Content: "查看本地容器", ReplaceMessageID: lastUser})
	if err != nil {
		t.Fatal(err)
	}
	if run := runtimeFinished(t, m, edited.ID); run.Status != StateSucceeded {
		t.Fatalf("edited run: %+v", run)
	}
	for _, run := range []Run{first, continued, edited} {
		for _, schema := range bridge.Schemas() {
			c, ok := dockerSnapshotTool(*run.Snapshot, schema.Name)
			if retiredFromNewChats(schema.Name) {
				if ok {
					t.Fatalf("run %s unexpectedly kept retired tool %s", run.ID, schema.Name)
				}
				continue
			}
			if !ok || c.Source != "builtin" || c.CatalogDigest != hstate.DigestJSON(runtimeSchemas[schema.Name]) || !reflect.DeepEqual(c.SearchNames, schema.SearchNames) {
				t.Fatalf("run %s lost registered tool %s: %+v", run.ID, schema.Name, c)
			}
		}
		for _, name := range retired {
			if _, ok := dockerSnapshotTool(*run.Snapshot, name); ok {
				t.Errorf("运行 %s 仍含退役工具 %s", run.ID, name)
			}
			raw, _ := json.Marshal(map[string]any{"query": name})
			result, err := searchTools(*run.Snapshot, raw)
			var page toolSearchResult
			if err != nil || json.Unmarshal(result.Value, &page) != nil {
				t.Fatalf("搜索 %s：%s %v", name, result.Value, err)
			}
			if contains(page.Loaded, name) {
				t.Errorf("搜索加载了退役工具 %s", name)
			}
			for _, match := range page.Matches {
				if match.Name == name {
					t.Errorf("搜索返回了退役工具 %s", name)
				}
			}
		}
		if run.Snapshot.ToolLoading != onDemandToolsV2 || len(run.Snapshot.EagerTools) != 0 {
			t.Fatalf("Docker suite was eagerly injected: %+v", run.Snapshot)
		}
	}
	saved, err := m.GetEnvironment(ctx, session.ID)
	if err != nil || !reflect.DeepEqual(saved, oldEnv) {
		t.Fatalf("saved environment changed: %+v %v", saved, err)
	}
	stillOld, _ := json.Marshal(oldSnapshot)
	if string(stillOld) != string(oldBytes) {
		t.Fatal("accepted old snapshot changed")
	}
}

func TestDockerSearchFindsLocalListsBeforePullTaskObservers(t *testing.T) {
	bridge, _ := dockerCatalogBridge(t)
	m := runtimeManager(t, &runtimeTestTools{}, func(d *Deps) { d.Tools = bridge })
	snapshot, err := m.snapshotForAgent(context.Background(), Environment{}, "")
	if err != nil {
		t.Fatal(err)
	}
	for _, test := range []struct{ query, want string }{
		{"现在系统里面有什么 docker 镜像", "docker_images_list"},
		{"镜像列表 images", "docker_images_list"},
		{"docker images list", "docker_images_list"},
		{"容器列表", "docker_containers_list"},
		{"docker ps", "docker_containers_list"},
		{"容器详情", "docker_container_inspect"},
		{"docker image inspect", "docker_image_inspect"},
		{"启动容器", "docker_container_power"},
		{"停止容器", "docker_container_power"},
		{"重启容器", "docker_container_power"},
		{"拉取镜像", "docker_image_pull"},
		{"镜像拉取", "docker_image_pull"},
		{"下载镜像", "docker_image_pull"},
		{"拉取 MySQL 镜像", "docker_image_pull"},
		{"docker pull", "docker_image_pull"},
		{"docker image pull", "docker_image_pull"},
		{"docker_image_pull", "docker_image_pull"},
		{"查询镜像拉取状态", "docker_image_pull_get"},
		{"docker pull status", "docker_image_pull_get"},
	} {
		raw, _ := json.Marshal(map[string]any{"query": test.query})
		result, err := searchTools(snapshot, raw)
		var page toolSearchResult
		if err != nil || json.Unmarshal(result.Value, &page) != nil || len(page.Matches) == 0 || page.Matches[0].Name != test.want {
			t.Errorf("query=%q want=%s result=%s err=%v", test.query, test.want, result.Value, err)
		}
	}
	result, err := searchTools(snapshot, json.RawMessage(`{"query":"docker"}`))
	var page toolSearchResult
	if err != nil || json.Unmarshal(result.Value, &page) != nil {
		t.Fatal(err)
	}
	var names []string
	for _, match := range page.Matches {
		names = append(names, match.Name)
	}
	if !contains(names, "docker_images_list") || !contains(names, "docker_containers_list") {
		t.Fatalf("generic Docker search hid local lists: %s", result.Value)
	}

	if err := configureLoadingBudget(&snapshot, Run{Model: &model.Profile{ContextTokens: 65536, OutputTokens: 4096}}, ""); err != nil {
		t.Fatal(err)
	}
	result, err = searchToolsWithBudget(snapshot, json.RawMessage(`{"limit":5,"query":"docker 镜像列表与拉取"}`), nil)
	page = toolSearchResult{}
	if err != nil || json.Unmarshal(result.Value, &page) != nil || !contains(page.Loaded, "docker_images_list") || !contains(page.Loaded, "docker_image_pull") {
		t.Fatalf("首屏搜索未同时加载镜像清单和拉取提交工具：%s %v", result.Value, err)
	}
}

func TestDockerListTruncationReachesCallAndModel(t *testing.T) {
	for _, name := range []string{"docker_containers_list", "docker_images_list"} {
		for _, count := range []int{200, 201} {
			t.Run(fmt.Sprintf("%s/%d", name, count), func(t *testing.T) {
				bridge, views := dockerCatalogBridge(t)
				for index := range count {
					id := fmt.Sprintf("%064x", index+1)
					views.containerRows = append(views.containerRows, contract.Container{ID: id, Name: "local-container"})
					views.imageRows = append(views.imageRows, contract.ContainerImage{ID: id, Name: "local-image", Tag: "latest"})
				}
				var inference atomic.Int32
				modelReceipt := make(chan string, 1)
				m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, request model.Request) (model.Response, error) {
					if request.ToolChoice == "store_working_memory" {
						return memoryReply(request), nil
					}
					switch inference.Add(1) {
					case 1:
						return searchReply(name), nil
					case 2:
						return toolReply(name), nil
					case 3:
						var result string
						for _, message := range request.Messages {
							if message.Role == "tool" {
								result = message.Content
							}
						}
						modelReceipt <- result
					}
					return finalReply("已读取本地清单"), nil
				}, func(d *Deps) { d.Tools = bridge })
				run := submitAgentTest(t, m, session, "docker-list-truncation", "查看本地清单")
				if finished := runtimeFinished(t, m, run.ID); finished.Status != StateSucceeded {
					t.Fatalf("list failed: %s %+v", finished.Status, finished.Error)
				}
				calls, err := m.Calls(context.Background(), run.ID, "", 50)
				if err != nil || len(calls.Items) != 2 || calls.Items[1].Tool != name {
					t.Fatalf("missing list receipt: %+v %v", calls, err)
				}
				call := calls.Items[1]
				wantTruncated := count > 200
				var items []json.RawMessage
				if err := json.Unmarshal(call.Result, &items); err != nil || len(items) != 200 || call.Truncated != wantTruncated {
					t.Fatalf("stored list has %d rows, truncated=%v, error=%v", len(items), call.Truncated, err)
				}
				var receipt struct {
					Result    json.RawMessage `json:"result"`
					Truncated *bool           `json:"truncated"`
				}
				select {
				case content := <-modelReceipt:
					if err := json.Unmarshal([]byte(content), &receipt); err != nil {
						t.Fatalf("invalid model receipt: %v", err)
					}
				default:
					t.Fatal("list result never reached the model")
				}
				if receipt.Truncated == nil || *receipt.Truncated != wantTruncated || string(receipt.Result) != string(call.Result) {
					t.Fatal("model receipt differs from the stored list or truncation flag")
				}
			})
		}
	}
}

func TestDockerDetailsExecuteThroughKardiaWithExactAuthorization(t *testing.T) {
	for _, test := range []struct{ name, id, want string }{
		{"docker_container_inspect", strings.Repeat("c", 64), "local-web"},
		{"docker_image_inspect", strings.Repeat("a", 64), "local-nginx"},
	} {
		t.Run(test.name, func(t *testing.T) {
			bridge, _ := dockerCatalogBridge(t)
			var step atomic.Int32
			m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, request model.Request) (model.Response, error) {
				if request.ToolChoice == "store_working_memory" {
					return memoryReply(request), nil
				}
				switch step.Add(1) {
				case 1:
					return searchReply(test.name), nil
				case 2:
					response := toolReply(test.name)
					arguments := map[string]any{"id": test.id}
					if test.name == "docker_container_inspect" {
						arguments["detail"] = true
					}
					response.ToolCalls[0].Arguments, _ = json.Marshal(arguments)
					return response, nil
				default:
					text := allRequestText(request)
					if !strings.Contains(text, test.want) || strings.Contains(text, "secret-command") || strings.Contains(text, "secret-token") {
						t.Errorf("invalid detail projection: %s", text)
					}
					if test.name == "docker_container_inspect" && !strings.Contains(text, `"envKeys":["TOKEN"]`) {
						t.Errorf("version 6 inspection lost its detail projection: %s", text)
					}
					return finalReply("已核对本地对象"), nil
				}
			}, func(d *Deps) { d.Tools = bridge })
			run, _, err := m.CreateTask(context.Background(), session.ID, AgentInput{RequestID: "docker-detail", Content: "查看详情", AuthorizationMode: AuthorizationOnDemand})
			if err != nil {
				t.Fatal(err)
			}
			finished := runtimeFinished(t, m, run.ID)
			if finished.Status != StateSucceeded {
				t.Fatalf("detail failed: status=%s error=%+v", finished.Status, finished.Error)
			}
			approvals, err := m.ApprovalsByRun(context.Background(), "", run.ID)
			if err != nil || len(approvals) != 0 {
				t.Fatalf("detail required approval: %+v %v", approvals, err)
			}
			if test.name == "docker_container_inspect" {
				calls, err := m.Calls(context.Background(), run.ID, "", 50)
				if err != nil || len(calls.Items) != 2 || calls.Items[1].Tool != test.name {
					t.Fatalf("missing persisted inspect receipt: %+v %v", calls, err)
				}
				assertDockerInspectProjection(t, calls.Items[1].Result, true, false)
			}
		})
	}
}

func assertDockerInspectProjection(t *testing.T, raw []byte, detail, source bool) {
	t.Helper()
	for _, secret := range []string{"secret-token", "secret-command", "secret-label", "/private/program-path"} {
		if strings.Contains(string(raw), secret) {
			t.Errorf("inspect leaked %q: %s", secret, raw)
		}
	}
	if strings.Contains(string(raw), dockerCatalogMountSource) != source {
		t.Errorf("unexpected mount source visibility: %s", raw)
	}
	keys := strings.Fields("id name status imageId imageRef ports createdAt startedAt restartPolicy")
	if detail {
		keys = append(keys, strings.Fields("health exitCode oomKilled networkMode networks mounts envKeys program argumentCount compose memoryLimitBytes nanoCpus cpuQuota cpuPeriod pidsLimit restartMaxRetries ownership exposure")...)
	}
	row := assertDockerInspectKeys(t, raw, keys)
	if string(row["id"]) != `"`+strings.Repeat("c", 64)+`"` || string(row["name"]) != `"local-web"` {
		t.Errorf("missing container identity: %s", raw)
	}
	if !detail {
		return
	}
	for key, want := range map[string]string{
		"health": `"healthy"`, "exitCode": "0", "oomKilled": "false", "networkMode": `"bridge"`,
		"envKeys": `["TOKEN"]`, "program": `"nginx"`, "argumentCount": "2",
		"compose": `{"project":"local-project","service":"web"}`, "ownership": `"user"`, "exposure": `["root-user"]`,
		"memoryLimitBytes": "536870912", "nanoCpus": "1000000000", "cpuQuota": "100000", "cpuPeriod": "100000", "pidsLimit": "128", "restartMaxRetries": "3",
	} {
		if string(row[key]) != want {
			t.Errorf("%s = %s, want %s", key, row[key], want)
		}
	}
	var networks, mounts []json.RawMessage
	if err := json.Unmarshal(row["networks"], &networks); err != nil || len(networks) != 2 {
		t.Fatalf("invalid networks: %s (%v)", row["networks"], err)
	}
	network := assertDockerInspectKeys(t, networks[0], []string{"name", "id", "ipv4", "ipv6"})
	if string(network["name"]) != `"bridge"` || string(network["id"]) != `"bridge-id"` || string(network["ipv4"]) != `"172.18.0.2"` || string(network["ipv6"]) != `"fd00::2"` {
		t.Errorf("missing endpoint facts: %s", networks[0])
	}
	assertDockerInspectKeys(t, networks[1], []string{"name"})
	if err := json.Unmarshal(row["mounts"], &mounts); err != nil || len(mounts) != 2 {
		t.Fatalf("invalid mounts: %s (%v)", row["mounts"], err)
	}
	for i, facts := range []map[string]string{
		{"type": `"volume"`, "name": `"local-data"`, "destination": `"/data"`, "writable": "true"},
		{"type": `"bind"`, "destination": `"/config"`, "writable": "false"},
	} {
		if source {
			facts["source"] = `"` + dockerCatalogMountSource + `"`
		}
		var mountKeys []string
		for key := range facts {
			mountKeys = append(mountKeys, key)
		}
		mount := assertDockerInspectKeys(t, mounts[i], mountKeys)
		for key, want := range facts {
			if string(mount[key]) != want {
				t.Errorf("mount %d %s = %s, want %s", i, key, mount[key], want)
			}
		}
	}
}

func assertDockerInspectKeys(t *testing.T, raw []byte, want []string) map[string]json.RawMessage {
	t.Helper()
	var row map[string]json.RawMessage
	if err := json.Unmarshal(raw, &row); err != nil {
		t.Fatalf("invalid inspect object: %s (%v)", raw, err)
	}
	var got []string
	for key := range row {
		got = append(got, key)
	}
	sort.Strings(got)
	sort.Strings(want)
	if !reflect.DeepEqual(got, want) {
		t.Errorf("inspect keys = %v, want %v", got, want)
	}
	return row
}

func TestDockerKardiaExecutionAndDiscoveryKeepStablePromptCachePrefix(t *testing.T) {
	bridge, views := dockerCatalogBridge(t)
	var step atomic.Int32
	var mu sync.Mutex
	var requests []model.Request
	m, session, _ := agentManager(t, func(_ context.Context, _ model.Profile, request model.Request) (model.Response, error) {
		if request.ToolChoice == "store_working_memory" {
			return memoryReply(request), nil
		}
		mu.Lock()
		requests = append(requests, request)
		mu.Unlock()
		switch step.Add(1) {
		case 1:
			return searchReply("docker_images_list"), nil
		case 2:
			return toolReply("docker_images_list"), nil
		case 3:
			if !strings.Contains(allRequestText(request), "local-nginx") {
				t.Error("local image result did not reach model")
			}
			return searchReply("docker_container_inspect"), nil
		case 4:
			// 生命周期已收敛：docker_container_start 退役，搜索意图由 docker_container_power 承接。
			return searchReply("docker_container_power"), nil
		case 5:
			return searchReply("docker_images_list"), nil
		default:
			return finalReply("本地有 local-nginx:1.27"), nil
		}
	}, func(d *Deps) { d.Tools = bridge })
	saveOldDockerSelection(t, m, session)
	run := submitAgentTest(t, m, session, "docker-cache", "现在系统里面有什么 docker 镜像")
	finished := runtimeFinished(t, m, run.ID)
	if finished.Status != StateSucceeded || views.images.Load() != 1 {
		calls, _ := m.Calls(context.Background(), run.ID, "", 50)
		raw, _ := json.Marshal(calls)
		t.Fatalf("run error=%+v list calls=%d calls=%s", finished.Error, views.images.Load(), raw)
	}
	mu.Lock()
	captured := append([]model.Request(nil), requests...)
	mu.Unlock()
	if len(captured) != 6 {
		t.Fatalf("requests=%d", len(captured))
	}
	if len(captured[0].Tools) != 3 {
		t.Fatalf("initial catalog injected: tools=%v", toolNamesOf(captured[0].Tools))
	}
	for index := 1; index < len(captured); index++ {
		requireRequestPrefix(t, captured[index-1], captured[index])
		requireToolNamesPrefix(t, captured[index-1].Tools, captured[index].Tools)
		if captured[index].Messages[0].Content != captured[0].Messages[0].Content || captured[index].Messages[1].Content != captured[0].Messages[1].Content {
			t.Fatal("stable header changed with Docker results or loaded tools")
		}
	}
	last := captured[len(captured)-1]
	names := toolNamesOf(last.Tools)
	if len(names) != 6 || !reflect.DeepEqual(names[3:], []string{"docker_images_list", "docker_container_inspect", "docker_container_power"}) {
		t.Fatalf("discovery reordered existing definitions: %v", names)
	}
	rawTools, _ := json.Marshal(last.Tools)
	if strings.Contains(string(rawTools), "searchNames") || strings.Contains(string(rawTools), "已安装镜像") {
		t.Fatalf("search-only aliases leaked to model definitions: %s", rawTools)
	}
	loaded, err := m.loadedToolsV2(context.Background(), finished.ID, *finished.Snapshot)
	if err != nil || !reflect.DeepEqual(loaded.Order, names[3:]) {
		t.Fatalf("persisted discovery order changed: %v %v", loaded.Order, err)
	}
	approvals, err := m.ApprovalsByRun(context.Background(), "", run.ID)
	if err != nil || len(approvals) != 0 {
		t.Fatalf("confirmed local reads required approval: %+v %v", approvals, err)
	}
}

type dockerSelectionTools struct {
	runtimeTestTools
	schemas []tools.PublicSchema
}

func (t *dockerSelectionTools) Schemas() []tools.PublicSchema { return t.schemas }

func TestDockerAutomaticCatalogNeverAddsUnreviewedOrHumanTools(t *testing.T) {
	audited := []string{
		"docker_containers_list", "docker_images_list", "docker_context_view", "docker_registry_list", "docker_registry_probe",
		"docker_container_inspect", "docker_image_inspect", "docker_container_create_restricted", "docker_container_create_service",
		"docker_container_power", "docker_container_remove",
		"docker_image_search", "docker_image_tags", "docker_image_pull", "docker_image_pull_get", "docker_image_pull_cancel", "docker_container_logs", "docker_image_remove", "docker_container_exec",
		"docker_container_stats", "docker_networks_list", "docker_volumes_list", "docker_container_update",
		"docker_container_recreate_preview", "docker_container_recreate",
		"docker_host_capacity",
	}
	var registered []tools.PublicSchema
	for _, name := range audited {
		registered = append(registered, tools.PublicSchema{Name: name, Metadata: tools.Metadata{Domain: "docker", Exposure: "agent"}})
	}
	registered = append(registered,
		tools.PublicSchema{Name: "docker_engine_request", Metadata: tools.Metadata{Domain: "docker", Exposure: "agent"}},
		tools.PublicSchema{Name: "docker_container_attach", Metadata: tools.Metadata{Domain: "docker", Exposure: "agent"}},
		tools.PublicSchema{Name: "docker_images_list", Metadata: tools.Metadata{Domain: "docker", Exposure: "human"}},
		tools.PublicSchema{Name: "docker_container_inspect", Metadata: tools.Metadata{Domain: "other", Exposure: "agent"}},
	)
	m := &Manager{deps: Deps{Tools: &dockerSelectionTools{schemas: registered}}}
	before := Environment{Tools: []string{"already_selected"}}
	want := append([]string{"already_selected"}, audited...)
	sort.Strings(want[1:])
	if got := m.withDockerTools(before); !reflect.DeepEqual(got.Tools, want) {
		t.Fatalf("audited docker tools not added exactly once: %v", got.Tools)
	}
	unaudited := &Manager{deps: Deps{Tools: &dockerSelectionTools{schemas: []tools.PublicSchema{
		{Name: "docker_engine_request", Metadata: tools.Metadata{Domain: "docker", Exposure: "agent"}},
		{Name: "docker_container_attach", Metadata: tools.Metadata{Domain: "docker", Exposure: "agent"}},
		{Name: "docker_images_list", Metadata: tools.Metadata{Domain: "docker", Exposure: "human"}},
		{Name: "docker_container_inspect", Metadata: tools.Metadata{Domain: "other", Exposure: "agent"}},
	}}}}
	unchanged := Environment{Tools: []string{"already_selected"}}
	if got := unaudited.withDockerTools(unchanged); !reflect.DeepEqual(got, unchanged) {
		t.Fatalf("unaudited tools added: %+v", got)
	}
}

func TestDockerContainerLogsIsConfirmedPlatformRead(t *testing.T) {
	logs := Capability{Name: "docker_container_logs", Source: "builtin", ReadOnly: true, Metadata: tools.Metadata{Domain: "docker", Exposure: "agent", ReadOnly: true}}
	if !confirmedPlatformRead(logs) {
		t.Fatal("docker_container_logs is not a confirmed platform read")
	}
	exec := Capability{Name: "docker_container_exec", Source: "builtin", ReadOnly: true, Metadata: tools.Metadata{Domain: "docker", Exposure: "agent", ReadOnly: true}}
	if confirmedPlatformRead(exec) {
		t.Fatal("unaudited docker read granted approval-free access")
	}
	createService := Capability{Name: "docker_container_create_service", Source: "builtin", ReadOnly: true, Metadata: tools.Metadata{Domain: "docker", Exposure: "agent", ReadOnly: true}}
	if confirmedPlatformRead(createService) {
		t.Fatal("write-effect docker tool granted approval-free access")
	}
}
