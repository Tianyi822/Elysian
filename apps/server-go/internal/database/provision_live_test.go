package database

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"elysian/server/internal/contract"
	"elysian/server/internal/seam"
)

// 真实镜像联调，只在显式开启时运行（ELYSIAN_TEST_DATABASE_LIVE=1）。只创建并清理自己的
// 临时容器：不发布端口、不挂宿主目录，内存与进程数受限。这里验证的是假 Engine 证明不了的
// 环境事实：官方镜像的管理员账号能否经容器内回环 TCP 登录、初始化阶段的临时实例是否被
// 探测避开、建库脚本与回读输出的真实格式、新用户的最小权限、Redis ACL 落盘后重启仍有效。
// 镜像须已在本机，缺镜像时跳过而不代拉。

const (
	liveMySQLImage      = "mysql:8.0"
	liveMariaDBImage    = "mariadb:10.11"
	liveMariaDB114Image = "mariadb:11.4"
	liveRedisImage      = "redis:7"
	liveTestLabel       = "elysian.test"
	liveTestValue       = "database-live"
)

// liveSocketTransport 是只走 Docker 套接字的 Engine 传输器，形状与生产传输器一致。
type liveSocketTransport struct{ client *http.Client }

func newLiveSocketTransport(socket string) *liveSocketTransport {
	transport := &http.Transport{
		DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
			return (&net.Dialer{}).DialContext(ctx, "unix", socket)
		},
		DisableCompression: true,
	}
	return &liveSocketTransport{client: &http.Client{Transport: transport}}
}

func (t *liveSocketTransport) newRequest(ctx context.Context, req seam.EngineRequest) (*http.Request, error) {
	target := "http://docker" + seam.EngineAPIPrefix + req.Path
	if len(req.Query) > 0 {
		target += "?" + req.Query.Encode()
	}
	var body io.Reader
	if len(req.Body) > 0 {
		body = bytes.NewReader(req.Body)
	}
	request, err := http.NewRequestWithContext(ctx, req.Method, target, body)
	if err != nil {
		return nil, err
	}
	if len(req.Body) > 0 {
		request.Header.Set("Content-Type", "application/json")
	}
	return request, nil
}

func (t *liveSocketTransport) Request(ctx context.Context, req seam.EngineRequest) (seam.EngineResponse, error) {
	request, err := t.newRequest(ctx, req)
	if err != nil {
		return seam.EngineResponse{}, err
	}
	response, err := t.client.Do(request)
	if err != nil {
		return seam.EngineResponse{}, err
	}
	defer response.Body.Close()
	raw, err := io.ReadAll(response.Body)
	return seam.EngineResponse{Status: response.StatusCode, Body: raw}, err
}

func (t *liveSocketTransport) Stream(ctx context.Context, req seam.EngineRequest, onChunk func([]byte)) (seam.EngineResponse, error) {
	request, err := t.newRequest(ctx, req)
	if err != nil {
		return seam.EngineResponse{}, err
	}
	response, err := t.client.Do(request)
	if err != nil {
		return seam.EngineResponse{}, err
	}
	defer response.Body.Close()
	if onChunk == nil {
		_, err = io.Copy(io.Discard, response.Body)
		return seam.EngineResponse{Status: response.StatusCode}, err
	}
	buffer := make([]byte, 16<<10)
	for {
		n, err := response.Body.Read(buffer)
		if n > 0 {
			onChunk(buffer[:n])
		}
		if err == io.EOF {
			return seam.EngineResponse{Status: response.StatusCode}, nil
		}
		if err != nil {
			return seam.EngineResponse{}, err
		}
	}
}

func liveSocketPath() string {
	if socket := os.Getenv("ELYSIAN_TEST_DOCKER_EXEC_SOCKET"); socket != "" {
		return socket
	}
	return "/var/run/docker.sock"
}

func liveEngine(t *testing.T, method, path string, query url.Values, body any) seam.EngineResponse {
	t.Helper()
	var raw []byte
	if body != nil {
		raw, _ = json.Marshal(body)
	}
	response, err := newLiveSocketTransport(liveSocketPath()).Request(context.Background(), seam.EngineRequest{Method: method, Path: path, Query: query, Body: raw, Timeout: 30 * time.Second})
	if err != nil {
		t.Fatalf("Engine %s %s 失败：%v", method, path, err)
	}
	return response
}

func liveImagePresent(t *testing.T, ref string) bool {
	t.Helper()
	return liveEngine(t, http.MethodGet, "/images/"+url.PathEscape(ref)+"/json", nil, nil).Status == http.StatusOK
}

// liveContainer 创建并启动一个临时容器，用例结束时连同匿名卷一起删除。
func liveContainer(t *testing.T, transport seam.DockerTransport, spec map[string]any) string {
	t.Helper()
	raw, _ := json.Marshal(spec)
	response, err := transport.Request(context.Background(), seam.EngineRequest{Method: http.MethodPost, Path: "/containers/create",
		Query: url.Values{"name": {"elysian-db-live-" + strings.ToLower(randomAdminPassword()[:12])}}, Body: raw, Timeout: 30 * time.Second})
	var created struct {
		ID string `json:"Id"`
	}
	if err != nil || response.Status != http.StatusCreated || json.Unmarshal(response.Body, &created) != nil || created.ID == "" {
		t.Fatalf("创建临时容器失败：%d %v %s", response.Status, err, response.Body)
	}
	t.Cleanup(func() {
		removed, err := transport.Request(context.Background(), seam.EngineRequest{Method: http.MethodDelete, Path: "/containers/" + created.ID,
			Query: url.Values{"force": {"1"}, "v": {"1"}}, Timeout: 30 * time.Second})
		if err != nil || removed.Status != http.StatusNoContent {
			t.Errorf("清理临时容器失败：%d %v", removed.Status, err)
		}
	})
	response, err = transport.Request(context.Background(), seam.EngineRequest{Method: http.MethodPost, Path: "/containers/" + created.ID + "/start", Timeout: 30 * time.Second})
	if err != nil || response.Status != http.StatusNoContent {
		t.Fatalf("启动临时容器失败：%d %v %s", response.Status, err, response.Body)
	}
	return created.ID
}

// liveExec 在容器内执行一条命令；命令结束但退出码非零不算测试框架错误。
func liveExec(t *testing.T, docker *dockerAPI, id string, argv, env []string) adminResult {
	t.Helper()
	result, err := docker.exec(context.Background(), adminExec{containerID: id, argv: argv, env: env, timeout: time.Minute})
	if err != nil {
		t.Fatalf("容器内命令未能确认退出：%v", err)
	}
	return result
}

func liveDatabaseAPI(t *testing.T) *dockerAPI {
	t.Helper()
	if os.Getenv("ELYSIAN_TEST_DATABASE_LIVE") != "1" {
		t.Skip("需要显式开启真实数据库镜像联调（ELYSIAN_TEST_DATABASE_LIVE=1）")
	}
	return newDockerAPI(newLiveSocketTransport(liveSocketPath()), nil)
}

func TestLiveInstanceCreateLeavesOnlyEngineObjects(t *testing.T) {
	for _, tc := range []struct{ engine, image string }{
		{engineMySQL, liveMySQLImage}, {engineMariaDB, liveMariaDBImage}, {engineMariaDB, liveMariaDB114Image}, {engineRedis, liveRedisImage},
	} {
		t.Run(tc.image, func(t *testing.T) {
			docker := liveDatabaseAPI(t)
			if !liveImagePresent(t, tc.image) {
				t.Skipf("本机没有 %s 镜像", tc.image)
			}
			repo, tag := splitImageRef(tc.image)
			image, err := docker.request(t.Context(), http.MethodGet, "/images/"+url.PathEscape(tc.image)+"/json", nil, nil)
			var imageInfo struct {
				ID string `json:"Id"`
			}
			if err != nil || image.Status != http.StatusOK || json.Unmarshal(image.Body, &imageInfo) != nil || imageInfo.ID == "" {
				t.Fatalf("读取测试镜像身份失败：%d %v", image.Status, err)
			}
			listImages := func(context.Context) ([]contract.ContainerImage, error) {
				return []contract.ContainerImage{{ID: imageInfo.ID, Name: repo, Tag: tag}}, nil
			}
			docker.listImages = listImages
			root := t.TempDir()
			registry := newFileDatabaseRegistry(filepath.Join(root, "databases.json"))
			input := InstanceCreateInput{Engine: tc.engine, Version: tag, InstanceName: "elysian-db-live-" + randomAdminPassword()[:12],
				ResourceTier: "small", NetworkScope: scopeContainerNet, RequestID: generateLogicalPassword() + "aaaaaaaaaaaaaaaa"}
			facade := &AgentFacade{authorize: func(context.Context) error { return nil }, operationRoot: filepath.Join(root, "tasks"),
				service: newDatabaseService(serviceDeps{registry: registry, docker: docker, admin: docker, listImages: listImages, hostCapacity: ampleMemory(),
					listContainers: func(ctx context.Context) ([]contract.Container, error) {
						rows, err := registry.list()
						containers := make([]contract.Container, 0, len(rows))
						for _, row := range rows {
							containers = append(containers, contract.Container{ID: row.ContainerID, Name: row.ContainerName, ImageRef: tc.image})
						}
						return containers, err
					}})}
			t.Cleanup(func() {
				ctx, cancel := context.WithTimeout(context.Background(), 45*time.Second)
				defer cancel()
				if err := facade.Close(ctx); err != nil {
					t.Error(err)
				}
				rows, err := registry.list()
				if err != nil {
					t.Error(err)
				}
				for _, row := range rows {
					if err := docker.removeManaged(ctx, row.ContainerID, row.VolumeName, tc.engine, tag); err != nil {
						t.Error(err)
					}
				}
			})
			task, err := facade.SubmitInstanceCreate(t.Context(), input)
			if err != nil {
				t.Fatal(err)
			}
			deadline := time.Now().Add(150 * time.Second)
			for task.State == ProvisionRunning && time.Now().Before(deadline) {
				time.Sleep(200 * time.Millisecond)
				task, err = facade.InspectProvision(t.Context(), task.ID)
				if err != nil {
					t.Fatal(err)
				}
			}
			var receipt instanceCreateReceipt
			if task.State != ProvisionSucceeded || json.Unmarshal(task.Result, &receipt) != nil ||
				!receipt.Instance.Reusable || len(receipt.Instance.Databases) != 0 {
				t.Fatalf("仅建实例任务未确认就绪：%+v %s", task, task.Result)
			}
			admin, err := facade.service.Reveal(t.Context(), receipt.Instance.ID)
			if err != nil || admin.Password == "" || strings.Contains(string(task.Result), admin.Password) {
				t.Fatal("管理员凭据须经单独的面板入口读取")
			}
			check, err := facade.CheckInstance(t.Context(), receipt.Instance.ID)
			checkJSON, marshalErr := json.Marshal(check)
			if err != nil || marshalErr != nil || check.Status != statusRunning || check.RegistrationState != stateActive ||
				check.AdminLogin != instanceLoginVerified || strings.Contains(string(checkJSON), admin.Password) {
				t.Fatalf("只读核对须确认实际登录且回执不含密码：%v", err)
			}
			if tc.engine == engineRedis {
				users := liveExec(t, docker, receipt.Instance.ID, redisClientArgs("--raw", "ACL", "USERS"), []string{"REDISCLI_AUTH=" + admin.Password})
				if users.exitCode != 0 || strings.TrimSpace(users.stdout) != "default" {
					t.Fatalf("Redis 实例只能有引擎默认管理员：%q", users.stdout)
				}
				liveDeleteInstance(t, facade, docker, receipt.Instance)
				return
			}
			client := "mysql"
			if tc.engine == engineMariaDB {
				client = "mariadb"
			}
			readback := liveExec(t, docker, receipt.Instance.ID,
				[]string{client, "--protocol=TCP", "-h127.0.0.1", "-uroot", "--batch", "--skip-column-names", "-e",
					"SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME NOT IN ('mysql','sys','information_schema','performance_schema'); SELECT COUNT(*) FROM mysql.user WHERE User NOT IN ('root','mysql','mysql.infoschema','mysql.session','mysql.sys','mariadb.sys','healthcheck');"},
				mysqlAdminEnv(admin))
			if readback.exitCode != 0 || strings.TrimSpace(readback.stdout) != "0\n0" {
				t.Fatalf("实例不得含非系统库或应用专属用户：exit=%d result=%q", readback.exitCode, readback.stdout)
			}
			requestID := generateLogicalPassword() + "bbbbbbbbbbbbbbbb"
			var logical ProvisionTask
			if tc.image == liveMariaDB114Image {
				liveCheckPendingMariaDB(t, facade, docker, receipt.Instance.ID)
				logical, err = facade.SubmitProvision(t.Context(), ProvisionInput{
					Engine: tc.engine, Version: tag, Instance: receipt.Instance.ID,
					Database: "web_shop", RequestID: requestID,
				})
			} else {
				logical, err = facade.submitWebLogical(t.Context(), webLogicalInput{
					InstanceID: receipt.Instance.ID, Database: "web_shop", RequestID: requestID,
				})
			}
			if err != nil {
				t.Fatal(err)
			}
			logical = waitProvision(t, &provisionFixture{facade: facade}, logical.ID)
			if logical.State != ProvisionSucceeded || logical.InstanceID != receipt.Instance.ID {
				t.Fatalf("面板建库未在指定实例完成：%+v", logical)
			}
			secret, err := facade.service.RevealUser(t.Context(), receipt.Instance.ID, "web_shop", "web_shop_user")
			if err != nil || secret.Password == "" || secret.Password == admin.Password {
				t.Fatal("应登记独立的专属用户凭据")
			}
			facts, err := docker.inspectLogical(t.Context(), adminTarget{containerID: receipt.Instance.ID, engine: tc.engine, admin: admin}, logicalPlan{database: "web_shop", username: secret.Username, password: secret.Password})
			if err != nil || !facts.Database || !facts.User || !facts.PasswordMatches || !facts.PermissionsMatch {
				t.Fatalf("未核实面板建库与专属授权：%+v %v", facts, err)
			}
			rows, err := registry.list()
			if err != nil || len(rows) != 1 || len(rows[0].Logical) != 1 {
				t.Fatal("未找到唯一的业务库登记")
			}
			if rows[0].State != stateActive {
				t.Fatal("在指定待核对实例完成建库后应提交 active 登记")
			}
			logicalID := rows[0].Logical[0].ID
			if err := facade.maintainSQL(t.Context(), receipt.Instance.ID, sqlMaintenanceView{Action: sqlResetPassword, LogicalID: logicalID}); err != nil {
				t.Fatalf("重设专属用户密码：%v", err)
			}
			newUser, err := facade.service.RevealUser(t.Context(), receipt.Instance.ID, "web_shop", secret.Username)
			if err != nil || newUser.Password == secret.Password || newUser.Password == "" {
				t.Fatal("必须存入专属用户经核验的新密码")
			}
			if err := docker.verify(t.Context(), adminTarget{containerID: receipt.Instance.ID, engine: tc.engine, admin: secret}); err == nil {
				t.Fatal("专属用户的旧密码不应再能登录")
			}
			if err := facade.maintainSQL(t.Context(), receipt.Instance.ID, sqlMaintenanceView{Action: sqlResetPassword}); err != nil {
				t.Fatalf("重设管理员密码：%v", err)
			}
			newAdmin, err := facade.service.Reveal(t.Context(), receipt.Instance.ID)
			if err != nil || newAdmin.Password == admin.Password || newAdmin.Password == "" {
				t.Fatal("必须存入管理员经核验的新密码")
			}
			if err := docker.verify(t.Context(), adminTarget{containerID: receipt.Instance.ID, engine: tc.engine, admin: admin}); err == nil {
				t.Fatal("管理员的旧密码不应再能登录")
			}
			sibling, err := facade.submitWebLogical(t.Context(), webLogicalInput{
				InstanceID: receipt.Instance.ID, Database: "keep_shop", RequestID: generateLogicalPassword() + "cccccccccccccccc",
			})
			if err != nil || waitProvision(t, &provisionFixture{facade: facade}, sibling.ID).State != ProvisionSucceeded {
				t.Fatalf("创建用于核实删除范围的第二个库：%v", err)
			}
			deleteInput := DeleteInput{ID: receipt.Instance.ID, InstanceName: receipt.Instance.Name, LogicalID: logicalID,
				Database: "web_shop", RequestID: generateLogicalPassword() + "dddddddddddddddd"}
			deleted, err := facade.SubmitDelete(t.Context(), deleteInput)
			if err != nil {
				t.Fatal(err)
			}
			deleted = waitProvision(t, &provisionFixture{facade: facade}, deleted.ID)
			if deleted.State != ProvisionSucceeded {
				t.Fatalf("删除业务库及账号：%+v", deleted)
			}
			replayed, err := facade.SubmitDelete(t.Context(), deleteInput)
			if err != nil || replayed.ID != deleted.ID || replayed.State != ProvisionSucceeded {
				t.Fatalf("同号重试必须返回原删除回执：%+v %v", replayed, err)
			}
			remaining, err := registry.list()
			if err != nil || len(remaining) != 1 || len(remaining[0].Logical) != 1 ||
				remaining[0].Logical[0].Name != "keep_shop" || remaining[0].Admin.Password != newAdmin.Password {
				t.Fatal("删除业务库须保留其他库、实例和管理员登记")
			}
			remainingFacts, err := docker.inspectLogical(t.Context(), adminTarget{containerID: receipt.Instance.ID, engine: tc.engine, admin: newAdmin}, logicalPlan{database: "web_shop", username: secret.Username, password: newUser.Password})
			if err != nil || remainingFacts.Database || remainingFacts.User {
				t.Fatalf("业务库及专属账号应已消失：%+v %v", remainingFacts, err)
			}
			database, user, err := docker.mysqlLogicalPresence(t.Context(),
				adminTarget{containerID: receipt.Instance.ID, engine: tc.engine, admin: newAdmin}, remaining[0].Logical[0])
			if err != nil || !database || !user {
				t.Fatalf("其他业务库及专属账号应保留：%t %t %v", database, user, err)
			}
			liveDeleteInstance(t, facade, docker, receipt.Instance)
		})
	}
}

func liveCheckPendingMariaDB(t *testing.T, facade *AgentFacade, docker *dockerAPI, id string) {
	t.Helper()
	if result := liveExec(t, docker, id, []string{"sh", "-c", "command -v mariadb >/dev/null && ! command -v mysql >/dev/null"}, nil); result.exitCode != 0 {
		t.Fatal("联调须覆盖仅提供 mariadb 客户端的镜像")
	}
	service := facade.service
	rows, err := service.rowsByContainer(id)
	if err != nil {
		t.Fatal(err)
	}
	row := rows[0]
	correct := row.Admin
	row.State = stateNeedsAttention
	row.Admin.Password = generateLogicalPassword()
	if err := service.deps.registry.put(row); err != nil {
		t.Fatal(err)
	}
	check, err := facade.CheckInstance(t.Context(), id)
	if err != nil || check.Status != statusRunning || check.RegistrationState != stateNeedsAttention || check.AdminLogin != instanceLoginFailed {
		t.Fatalf("运行中的实例使用错误凭据时应返回登录失败：%v", err)
	}
	if _, err := service.Reconcile(t.Context(), id); err == nil {
		t.Fatal("重新核对不得以运行中的容器掩盖管理员登录失败")
	}
	check, err = facade.CheckInstance(t.Context(), id)
	if err != nil || check.RegistrationState != stateNeedsAttention {
		t.Fatal("登录失败后须保留待核对登记")
	}
	row.Admin = correct
	if err := service.deps.registry.put(row); err != nil {
		t.Fatal(err)
	}
	check, err = facade.CheckInstance(t.Context(), id)
	if err != nil || check.RegistrationState != stateNeedsAttention || check.AdminLogin != instanceLoginVerified {
		t.Fatal("只读登录核对通过也不能擅自修改登记")
	}
	stored, err := service.rowsByContainer(id)
	if err != nil || stored[0].State != stateNeedsAttention {
		t.Fatal("只读核对后仍应读取到原登记状态")
	}
}

func liveDeleteInstance(t *testing.T, facade *AgentFacade, docker *dockerAPI, instance InstanceView) {
	t.Helper()
	rows, err := facade.service.rowsByContainer(instance.ID)
	if err != nil {
		t.Fatal(err)
	}
	volume := rows[0].VolumeName
	input := DeleteInput{ID: instance.ID, InstanceName: instance.Name, RequestID: generateLogicalPassword() + "eeeeeeeeeeeeeeee"}
	task, err := facade.SubmitDelete(t.Context(), input)
	if err != nil {
		t.Fatal(err)
	}
	task = waitProvision(t, &provisionFixture{facade: facade}, task.ID)
	if task.State != ProvisionFailed || task.Effect != ProvisionEffectNotDispatched {
		t.Fatalf("运行中的实例应在变更前被拒绝：%+v", task)
	}
	stop, err := docker.request(t.Context(), "POST", "/containers/"+instance.ID+"/stop", nil, nil)
	if err != nil || stop.Status != http.StatusNoContent {
		t.Fatalf("停止测试实例：%d %v", stop.Status, err)
	}
	input.RequestID = generateLogicalPassword() + "ffffffffffffffff"
	task, err = facade.SubmitDelete(t.Context(), input)
	if err != nil {
		t.Fatal(err)
	}
	task = waitProvision(t, &provisionFixture{facade: facade}, task.ID)
	if task.State != ProvisionSucceeded || docker.verifyRemoved(t.Context(), instance.ID, volume) != nil {
		t.Fatalf("实例和专属卷删除未获确认：%+v", task)
	}
	if _, err := facade.service.rowsByContainer(instance.ID); !isDatabaseNotFound(err) {
		t.Fatalf("实例登记应已清除：%v", err)
	}
}

func TestLiveMySQLProvisioningAgainstOfficialImage(t *testing.T) {
	for _, image := range []string{liveMySQLImage, liveMariaDBImage, liveMariaDB114Image} {
		t.Run(image, func(t *testing.T) { liveMySQLProvisioning(t, image) })
	}
}

func liveMySQLProvisioning(t *testing.T, image string) {
	docker := liveDatabaseAPI(t)
	transport := docker.transport
	if !liveImagePresent(t, image) {
		t.Skipf("本机没有 %s 镜像", image)
	}
	// 与面板创建受管实例时相同：只给 root 密码，不设置 MYSQL_ROOT_HOST。
	admin := databaseSecret{Username: "root", Password: randomAdminPassword()}
	engine, client := engineMySQL, "mysql"
	if image == liveMariaDBImage || image == liveMariaDB114Image {
		engine, client = engineMariaDB, "mariadb"
	}
	id := liveContainer(t, transport, map[string]any{
		"Image": image, "Labels": map[string]string{liveTestLabel: liveTestValue},
		"Env":        []string{"MYSQL_ROOT_PASSWORD=" + admin.Password},
		"HostConfig": map[string]any{"NetworkMode": "none", "Memory": int64(1 << 30), "PidsLimit": 512},
	})
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
	defer cancel()
	started := time.Now()
	target := adminTarget{containerID: id, engine: engine, admin: admin}
	if err := docker.waitMySQLReady(ctx, target); err != nil {
		t.Fatalf("实例未在限定时间内可登录（等待 %s）：%v", time.Since(started).Round(time.Second), err)
	}
	t.Logf("%s 首次可登录耗时 %s", image, time.Since(started).Round(time.Second))

	if err := docker.verify(ctx, target); err != nil {
		t.Fatalf("正确凭据应通过核验：%v", err)
	}
	for _, credentials := range []databaseSecret{
		{Username: admin.Username, Password: "invalid-password"},
		{Username: "invalid-user", Password: admin.Password},
	} {
		if err := docker.verify(ctx, adminTarget{containerID: id, engine: engineRedis, admin: credentials}); err == nil {
			t.Fatal("错误的 Redis 用户名或密码不得通过管理员核对")
		}
	}
	wrong := target
	wrong.admin.Password = "definitely-wrong-" + randomAdminPassword()
	if err := docker.verify(ctx, wrong); err == nil {
		t.Fatal("错误密码不得通过核验")
	}

	plan := logicalPlan{database: "shop", username: "shop_user", password: generateLogicalPassword()}
	if err := docker.createMySQLLogical(ctx, target, plan); err != nil {
		t.Fatalf("建库建用户失败：%v", err)
	}
	if err := docker.createMySQLLogical(ctx, target, plan); err != nil {
		t.Fatalf("重复执行建库应幂等：%v", err)
	}

	login := []string{client, "--protocol=TCP", "-h127.0.0.1", "-u" + plan.username, "--batch", "--skip-column-names"}
	own := liveExec(t, docker, id, append(append([]string{}, login...), "-e", "USE shop; CREATE TABLE items(i INT); INSERT INTO items VALUES (1),(2); SELECT COUNT(*) FROM items;"), []string{"MYSQL_PWD=" + plan.password})
	if own.exitCode != 0 || strings.TrimSpace(own.stdout) != "2" {
		t.Fatalf("新用户应能在自己的库里建表读写：exit=%d out=%q err=%q", own.exitCode, own.stdout, own.stderr)
	}
	for name, statement := range map[string]string{
		"读别的库":     "USE mysql; SELECT 1;",
		"新建别的库":    "CREATE DATABASE sneak;",
		"改授权表所在的库": "UPDATE mysql.user SET User='intruder' WHERE User='root';",
	} {
		denied := liveExec(t, docker, id, append(append([]string{}, login...), "-e", statement), []string{"MYSQL_PWD=" + plan.password})
		if denied.exitCode == 0 || !strings.Contains(denied.stdout+denied.stderr, "denied") {
			t.Errorf("%s 应被拒绝：exit=%d out=%q err=%q", name, denied.exitCode, denied.stdout, denied.stderr)
		}
	}
	// Use two independent schemas so each partial_revokes setting is exercised
	// by a fresh grant. Neighbor schemas contain only fixture data.
	for _, mode := range []string{"off", "on"} {
		if engine == engineMariaDB && mode == "on" {
			continue
		}
		adminSQL := func(query string) adminResult {
			args := []string{client, "--protocol=TCP", "-h127.0.0.1", "-uroot", "--batch", "--raw", "--skip-column-names", "-e", query}
			return liveExec(t, docker, id, args, mysqlAdminEnv(admin))
		}
		if engine == engineMySQL {
			if result := adminSQL("SET GLOBAL partial_revokes = " + mode); result.exitCode != 0 {
				t.Fatalf("无法设置临时测试实例的 partial_revokes=%s", mode)
			}
		}
		plan := logicalPlan{database: "tenant_" + mode, username: "tenant_" + mode + "_user", password: generateLogicalPassword()}
		neighbor := "tenantX" + mode
		if result := adminSQL("CREATE DATABASE " + neighbor + "; CREATE TABLE " + neighbor + ".fixture (id INT)"); result.exitCode != 0 {
			t.Fatal("无法创建隔离测试库")
		}
		if err := docker.createMySQLLogical(ctx, target, plan); err != nil {
			t.Fatalf("精确授权 %s: %v", mode, err)
		}
		facts, err := docker.inspectLogical(ctx, target, plan)
		if err != nil || !facts.PermissionsMatch {
			t.Fatalf("精确授权回读 %s: %+v %v", mode, facts, err)
		}
		args := []string{client, "--protocol=TCP", "-h127.0.0.1", "-u" + plan.username, "--batch", "--skip-column-names", "-e"}
		env := []string{"MYSQL_PWD=" + plan.password}
		if got := liveExec(t, docker, id, append(append([]string(nil), args...), "CREATE TABLE "+plan.database+".fixture (id INT)"), env); got.exitCode != 0 {
			t.Fatalf("专属用户应能写入自己的库，partial_revokes=%s", mode)
		}
		if got := liveExec(t, docker, id, append(append([]string(nil), args...), "SELECT id FROM "+neighbor+".fixture"), env); got.exitCode == 0 || !strings.Contains(got.stderr, "denied") {
			t.Fatalf("专属用户访问名称相近的库应被拒绝，partial_revokes=%s", mode)
		}
	}

}

func TestLiveRedisACLUserAgainstOfficialImage(t *testing.T) {
	docker := liveDatabaseAPI(t)
	transport := docker.transport
	if !liveImagePresent(t, liveRedisImage) {
		t.Skipf("本机没有 %s 镜像", liveRedisImage)
	}
	// 与面板创建受管实例时相同：ACL 文件先写进 /data，再以 --aclfile 启动。
	admin := databaseSecret{Username: "default", Password: randomAdminPassword()}
	id := liveContainer(t, transport, map[string]any{
		"Image": liveRedisImage, "Cmd": redisACLCommand(admin.Password), "Labels": map[string]string{liveTestLabel: liveTestValue},
		"HostConfig": map[string]any{"NetworkMode": "none", "Memory": 128 << 20, "PidsLimit": 64},
	})
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
	defer cancel()
	if err := docker.waitRedisReady(ctx, id, admin); err != nil {
		t.Fatalf("Redis 实例未在限定时间内就绪：%v", err)
	}
	target := adminTarget{containerID: id, engine: engineRedis, admin: admin}
	if err := docker.verify(ctx, target); err != nil {
		t.Fatalf("正确凭据应通过核验：%v", err)
	}
	plan := logicalPlan{database: "shop", username: "shop_user", password: generateLogicalPassword()}
	if err := docker.createRedisACLUser(ctx, id, admin, plan); err != nil {
		t.Fatalf("ACL 用户创建失败：%v", err)
	}
	if err := docker.createRedisACLUser(ctx, id, admin, plan); err != nil {
		t.Fatalf("重复创建 ACL 用户应幂等：%v", err)
	}
	asUser := []string{"redis-cli", "-h", "127.0.0.1", "--no-auth-warning", "--raw", "--user", plan.username}
	userEnv := []string{"REDISCLI_AUTH=" + plan.password}
	// The write is a prerequisite for the read.
	for _, tc := range []struct {
		name string
		argv []string
		want string
	}{
		{"写自己前缀的键", []string{"SET", "shop:1", "a"}, "OK"},
		{"读自己前缀的键", []string{"GET", "shop:1"}, "a"},
		{"协议握手", []string{"HELLO", "3"}, "server"},
		{"开启事务", []string{"MULTI"}, "OK"},
		{"自己前缀的频道", []string{"PUBLISH", "shop:news", "hello"}, "0"},
	} {
		if got := liveExec(t, docker, id, append(append([]string{}, asUser...), tc.argv...), userEnv); got.exitCode != 0 || !strings.Contains(got.stdout, tc.want) {
			t.Errorf("%s 应被允许：exit=%d out=%q err=%q", tc.name, got.exitCode, got.stdout, got.stderr)
		}
	}
	// 隔离边界（真实 Redis 7 的 ACL DRYRUN 逐条核实）：其他前缀、整库清空、影响其他连接的
	// 命令、函数与脚本、不受 key 前缀约束的 RANDOMKEY 与 KEYS、管理命令、别的频道都必须被拒。
	for name, argv := range map[string][]string{
		"写别的前缀":    {"SET", "other:1", "b"},
		"读别的前缀":    {"GET", "other:1"},
		"清空整库":     {"FLUSHALL"},
		"清空当前库":    {"FLUSHDB"},
		"掐断其他连接":   {"CLIENT", "KILL", "ID", "1"},
		"暂停其他连接":   {"CLIENT", "PAUSE", "1000"},
		"列出其他连接":   {"CLIENT", "LIST"},
		"加载函数":     {"FUNCTION", "LOAD", "redis.register_function('f', function() return 1 end)"},
		"执行脚本":     {"EVAL", "return 1", "0"},
		"随机读别人的键名": {"RANDOMKEY"},
		"全量键名":     {"KEYS", "shop:*"},
		"全库游标":     {"SCAN", "0"},
		"全库计数":     {"DBSIZE"},
		"全局频道":     {"PUBSUB", "CHANNELS"},
		"频道订阅计数":   {"PUBSUB", "NUMSUB", "other:news"},
		"执行管理命令":   {"CONFIG", "GET", "aclfile"},
		"迁移数据到别处":  {"MIGRATE", "10.0.0.1", "6379", "shop:1", "0", "100"},
		"写入序列化数据":  {"RESTORE", "shop:2", "0", "AAAA"},
		"发到别的频道":   {"PUBLISH", "other:news", "hello"},
	} {
		if got := liveExec(t, docker, id, append(append([]string{}, asUser...), argv...), userEnv); !strings.Contains(got.stdout, "NOPERM") {
			t.Errorf("%s 应被拒绝：exit=%d out=%q err=%q", name, got.exitCode, got.stdout, got.stderr)
		}
	}
	// ACL SAVE 之后重启实例，用户与规则必须仍然有效。
	if restarted := liveEngine(t, http.MethodPost, "/containers/"+id+"/restart", url.Values{"t": {"10"}}, nil); restarted.Status != http.StatusNoContent {
		t.Fatalf("重启临时容器失败：%d %s", restarted.Status, restarted.Body)
	}
	if err := docker.waitRedisReady(ctx, id, admin); err != nil {
		t.Fatalf("重启后实例未就绪：%v", err)
	}
	if again := liveExec(t, docker, id, append(append([]string{}, asUser...), "GET", "shop:1"), userEnv); again.exitCode != 0 || strings.TrimSpace(again.stdout) != "a" {
		t.Fatalf("重启后 ACL 用户及其数据应仍然有效：exit=%d out=%q err=%q", again.exitCode, again.stdout, again.stderr)
	}
	if stillDenied := liveExec(t, docker, id, append(append([]string{}, asUser...), "SET", "other:2", "c"), userEnv); stillDenied.exitCode == 0 && !strings.Contains(stillDenied.stdout+stillDenied.stderr, "NOPERM") {
		t.Fatalf("重启后前缀隔离应仍然生效：exit=%d out=%q", stillDenied.exitCode, stillDenied.stdout)
	}
}
