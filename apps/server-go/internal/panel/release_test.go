package panel

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"elysian/server/internal/config"
)

type releaseTransport struct{ address *url.URL }

func (r releaseTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	copy := req.Clone(req.Context())
	if copy.URL.Host == "github.com" {
		copy.URL.Scheme = r.address.Scheme
		copy.URL.Host = r.address.Host
	}
	return http.DefaultTransport.RoundTrip(copy)
}

func writeGitHubRelease(w http.ResponseWriter, tag string, assets []releaseAsset) {
	_ = json.NewEncoder(w).Encode(map[string]any{
		"tag_name": tag, "draft": false, "prerelease": false, "assets": assets,
	})
}

func writeGitHubCommit(w http.ResponseWriter, sha string) {
	_ = json.NewEncoder(w).Encode(map[string]any{"object": map[string]string{"type": "commit", "sha": sha}})
}

func writeGitHubLegacyRelease(w http.ResponseWriter, sha string, asset releaseAsset) {
	writeGitHubRelease(w, "build-"+sha, []releaseAsset{asset})
}

func githubAttachment(tag, name string, body []byte) releaseAsset {
	sum := sha256.Sum256(body)
	return releaseAsset{
		Name: name, URL: "https://github.com/" + panelRepository + "/releases/download/" + tag + "/" + name,
		Digest: "sha256:" + hex.EncodeToString(sum[:]), Size: int64(len(body)), State: "uploaded",
	}
}

func releaseArchive(t *testing.T, sha, arch string, change func(map[string][]byte)) []byte {
	t.Helper()
	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	binary, err := os.ReadFile(executable)
	if err != nil {
		t.Fatal(err)
	}
	sum := sha256.Sum256(binary)
	manifest := releaseManifest{Schema: "elysian-release/v1", Repository: panelRepository, Commit: sha, OS: "linux", Arch: arch, Files: map[string]string{"elysian": hex.EncodeToString(sum[:]), "platform-helper": hex.EncodeToString(sum[:])}}
	script := []byte("#!/usr/bin/env bash\nexit 0\n")
	scriptSum := sha256.Sum256(script)
	for _, name := range releaseScripts {
		manifest.Files["scripts/"+name] = hex.EncodeToString(scriptSum[:])
	}
	raw, _ := json.Marshal(manifest)
	files := map[string][]byte{"elysian": binary, "platform-helper": binary, "release.json": raw}
	for _, name := range releaseScripts {
		files["scripts/"+name] = script
	}
	if change != nil {
		change(files)
	}
	var output bytes.Buffer
	gzipWriter := gzip.NewWriter(&output)
	writer := tar.NewWriter(gzipWriter)
	for name, body := range files {
		if err := writer.WriteHeader(&tar.Header{Name: "elysian-linux-" + runtime.GOARCH + "/" + name, Mode: 0755, Typeflag: tar.TypeReg, Size: int64(len(body))}); err != nil {
			t.Fatal(err)
		}
		if _, err := writer.Write(body); err != nil {
			t.Fatal(err)
		}
	}
	if err := writer.Close(); err != nil {
		t.Fatal(err)
	}
	if err := gzipWriter.Close(); err != nil {
		t.Fatal(err)
	}
	return output.Bytes()
}
func releaseSourceFixture(t *testing.T, sha string, body []byte, change func(*releaseAsset)) (GitHubSource, *[]string) {
	t.Helper()
	requests := []string{}
	asset := githubAttachment("build-"+sha, "elysian-linux-"+runtime.GOARCH+".tar.gz", body)
	if change != nil {
		change(&asset)
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests = append(requests, r.URL.Path)
		repo := "/repos/" + panelRepository
		switch r.URL.Path {
		case repo + "/releases/latest":
			writeGitHubRelease(w, "v1.2.0", nil)
		case repo + "/git/ref/tags/v1.2.0":
			writeGitHubCommit(w, sha)
		case repo + "/releases/tags/build-" + sha:
			writeGitHubLegacyRelease(w, sha, asset)
		default:
			w.Write(body)
		}
	}))
	t.Cleanup(server.Close)
	address, _ := url.Parse(server.URL)
	return GitHubSource{API: server.URL, Client: &http.Client{Transport: releaseTransport{address}}}, &requests
}

func TestGitHubFormalReleaseChecksAndDownloadsWithoutBuildRelease(t *testing.T) {
	const tag = "v1.2.0"
	sha := strings.Repeat("a", 40)
	newerSHA := strings.Repeat("b", 40)
	archive := releaseArchive(t, sha, runtime.GOARCH, nil)
	index := releaseIndex{
		Schema: releaseIndexSchema, Repository: panelRepository, Commit: sha, OS: "linux",
		Artifacts: make(map[string]indexedArtifact),
	}
	var assets []releaseAsset
	for _, arch := range []string{"amd64", "arm64"} {
		name := "elysian-linux-" + arch + ".tar.gz"
		asset := githubAttachment(tag, name, archive)
		hash := strings.TrimPrefix(asset.Digest, "sha256:")
		index.Artifacts[arch] = indexedArtifact{Name: name, Size: asset.Size, SHA256: hash}
		assets = append(assets, asset, githubAttachment(tag, name+".sha256", []byte(hash+"  "+name+"\n")))
	}
	indexBody, err := json.Marshal(index)
	if err != nil {
		t.Fatal(err)
	}
	assets = append(assets, githubAttachment(tag, "release-index.json", indexBody))
	for _, scenario := range []string{"正式版", "更高版本尚未就绪", "下载仍锁定此前提交", "缺少另一架构", "索引摘要不符", "标签被移动"} {
		t.Run(scenario, func(t *testing.T) {
			formal := append([]releaseAsset(nil), assets...)
			body := indexBody
			switch scenario {
			case "缺少另一架构":
				remove := 0
				if runtime.GOARCH == "amd64" {
					remove = 2
				}
				formal = append(formal[:remove], formal[remove+1:]...)
			case "索引摘要不符":
				body = append(append([]byte(nil), indexBody...), '\n')
			}
			repo := "/repos/" + panelRepository
			base := "/" + panelRepository + "/releases/download/" + tag + "/"
			tagReads := 0
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				switch r.URL.Path {
				case repo + "/releases/latest":
					if scenario == "更高版本尚未就绪" || scenario == "下载仍锁定此前提交" {
						writeGitHubRelease(w, "v1.3.0", nil)
						return
					}
					writeGitHubRelease(w, tag, formal)
				case repo + "/releases":
					if r.URL.Query().Get("page") != "1" || r.URL.Query().Get("per_page") != "100" {
						t.Errorf("意外的分页参数：%s", r.URL.RawQuery)
					}
					isDraft := false
					_ = json.NewEncoder(w).Encode([]githubRelease{{Tag: tag, Draft: &isDraft, Prerelease: &isDraft, Assets: formal}})
				case repo + "/git/ref/tags/" + tag:
					tagReads++
					if scenario == "标签被移动" && tagReads == 2 {
						writeGitHubCommit(w, newerSHA)
						return
					}
					writeGitHubCommit(w, sha)
				case repo + "/git/ref/tags/v1.3.0":
					writeGitHubCommit(w, newerSHA)
				case repo + "/releases/tags/build-" + newerSHA:
					http.NotFound(w, r)
				case base + "release-index.json":
					_, _ = w.Write(body)
				case base + "elysian-linux-" + runtime.GOARCH + ".tar.gz":
					_, _ = w.Write(archive)
				default:
					t.Errorf("意外的 GitHub 请求：%s", r.URL.Path)
					http.NotFound(w, r)
				}
			}))
			defer server.Close()
			address, _ := url.Parse(server.URL)
			source := GitHubSource{API: server.URL, Client: &http.Client{Transport: releaseTransport{address}}}
			ctx := context.Background()
			var wantError string
			switch scenario {
			case "缺少另一架构":
				wantError = "尚未就绪"
			case "索引摘要不符":
				wantError = "发布索引大小或 SHA256 校验失败"
			case "标签被移动":
				wantError = "发版标签与提交不一致"
			}
			if scenario != "下载仍锁定此前提交" {
				manager := Manager{Source: source, Store: Store{Root: t.TempDir()}}
				update, err := manager.CheckFrom(ctx, ChannelRelease, SourceGitHub)
				if wantError != "" {
					if err == nil || !strings.Contains(err.Error(), wantError) {
						t.Fatalf("错误未透传：%+v %v", update, err)
					}
					return
				}
				if err != nil || update.TargetCommit != sha || update.ReleaseTag != tag || !update.Available {
					t.Fatalf("正式版未通过更新检查：%+v %v", update, err)
				}
			}
			destination := filepath.Join(t.TempDir(), "download")
			if err := source.Download(ctx, sha, destination); err != nil {
				t.Fatal(err)
			}
		})
	}
}

func TestPrecompiledDownloadVerifiesAndStagesPinnedRelease(t *testing.T) {
	sha := strings.Repeat("a", 40)
	source, requests := releaseSourceFixture(t, sha, releaseArchive(t, sha, runtime.GOARCH, nil), nil)
	directory := filepath.Join(t.TempDir(), "download")
	var progress []downloadProgress
	ctx := withDownloadProgress(context.Background(), func(value downloadProgress) error {
		progress = append(progress, value)
		return nil
	})
	if err := source.Download(ctx, sha, directory); err != nil {
		t.Fatal(err)
	}
	if len(progress) < 4 || progress[0].Status != "downloading" || progress[0].CompletedBytes != 0 || progress[len(progress)-2].Status != "verifying" || progress[len(progress)-1].Status != "ready" {
		t.Fatalf("下载、校验与就绪状态未依次上报：%+v", progress)
	}
	previous := int64(0)
	for _, value := range progress {
		if value.CompletedBytes < previous || value.CompletedBytes > value.TotalBytes || value.TotalBytes <= 0 || value.UpdatedAt.IsZero() {
			t.Fatalf("下载字节不是实测单调进度：%+v", progress)
		}
		previous = value.CompletedBytes
	}
	binary, err := stageRelease(directory, t.TempDir(), sha, "task")
	if err != nil {
		t.Fatal(err)
	}
	if info, err := os.Stat(binary); err != nil || info.Mode().Perm() != 0755 {
		t.Fatalf("未准备可执行版本：%v %v", info, err)
	}
	if len(*requests) != 4 || !strings.Contains((*requests)[2], "/releases/tags/build-"+sha) || !strings.Contains((*requests)[3], "/releases/download/build-"+sha+"/") {
		t.Fatalf("下载未锁定完整 SHA：%v", *requests)
	}
}

func TestReleaseDownloadHasIndependentBudget(t *testing.T) {
	sha := strings.Repeat("d", 40)
	body := releaseArchive(t, sha, runtime.GOARCH, nil)
	sum := sha256.Sum256(body)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { w.Write(body) }))
	defer server.Close()
	asset := releaseAsset{Name: "elysian-linux-" + runtime.GOARCH + ".tar.gz", URL: server.URL, Size: int64(len(body)), Digest: "sha256:" + hex.EncodeToString(sum[:])}
	// 元数据客户端的短超时不能截断安装包；安装包独立总预算为 30 分钟。
	client := &http.Client{Timeout: time.Nanosecond}
	if releaseDownloadTimeout != 30*time.Minute || releaseDownloadIdleTimeout != 2*time.Minute {
		t.Fatal("安装包总预算或无数据保护不符")
	}
	if err := downloadRelease(context.Background(), client, "GitHub", asset, sha, filepath.Join(t.TempDir(), "download")); err != nil {
		t.Fatal(err)
	}
	if client.Timeout != time.Nanosecond {
		t.Fatal("下载修改了共享元数据客户端")
	}
}
func TestPrecompiledDownloadRejectsDigestPlatformCommitAndFiles(t *testing.T) {
	sha := strings.Repeat("b", 40)
	for _, name := range []string{"digest", "commit", "arch", "file", "foreign-url", "size", "html", "manifest", "elf"} {
		t.Run(name, func(t *testing.T) {
			arch, commit := runtime.GOARCH, sha
			if name == "arch" {
				arch = "unsupported"
			}
			if name == "commit" {
				commit = strings.Repeat("c", 40)
			}
			body := releaseArchive(t, commit, arch, func(files map[string][]byte) {
				if name == "file" {
					files["elysian"] = []byte("replaced")
				}
				if name == "manifest" {
					delete(files, "release.json")
				}
				if name == "elf" {
					files["elysian"] = []byte("not an ELF")
					var manifest releaseManifest
					_ = json.Unmarshal(files["release.json"], &manifest)
					sum := sha256.Sum256(files["elysian"])
					manifest.Files["elysian"] = hex.EncodeToString(sum[:])
					files["release.json"], _ = json.Marshal(manifest)
				}
			})
			if name == "html" {
				body = []byte("<html>blocked</html>")
			}
			source, requests := releaseSourceFixture(t, sha, body, func(asset *releaseAsset) {
				if name == "digest" {
					asset.Digest = "sha256:" + strings.Repeat("0", 64)
				}
				if name == "foreign-url" {
					asset.URL = "https://example.com/binary"
				}
				if name == "size" {
					asset.Size++
				}
			})
			if err := source.Download(context.Background(), sha, filepath.Join(t.TempDir(), "download")); err == nil {
				t.Fatal("无效发布包被接受")
			}
			if name == "foreign-url" && len(*requests) != 3 {
				t.Fatal("下载了非 GitHub 文件")
			}
		})
	}
}

type verifyingSource struct {
	channelSource
	verificationError error
}

func (s *verifyingSource) VerifyArtifact(context.Context, string) error { return s.verificationError }

func TestUpdateCheckRequiresPublishedArtifact(t *testing.T) {
	w, r, h := setupWorker(t, "update")
	source := &verifyingSource{verificationError: errors.New("安装包尚未就绪")}
	m := Manager{Store: w.Store, Host: h, Source: source, Ports: r.OldPorts, Enabled: true}
	if _, err := m.CheckFrom(context.Background(), ChannelCommit, SourceGitHub); err == nil {
		t.Fatal("产物未就绪的提交不应成为可更新目标")
	}
	if _, err := os.Stat(w.Store.updateCheckPath(ChannelCommit, SourceGitHub)); !os.IsNotExist(err) {
		t.Fatal("未就绪目标被保存为已检查结果")
	}
	source.verificationError = nil
	if _, err := m.CheckFrom(context.Background(), ChannelCommit, SourceGitHub); err != nil {
		t.Fatal(err)
	}
}

func TestPrecompiledWorkerPreservesTransactionWithoutResourceStops(t *testing.T) {
	w, r, h := resourceFixture(t)
	r.UpdateDelivery = PrecompiledDelivery
	r.ResourcePlan = &ResourcePlan{PreflightID: strings.Repeat("e", 32), Targets: []string{}}
	r.ResourceTargets = nil
	h.available = 1202 << 20
	h.candidate = filepath.Join(w.install(), "releases", "new", "elysian")
	if err := os.MkdirAll(filepath.Dir(h.candidate), 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(h.candidate, []byte("new"), 0755); err != nil {
		t.Fatal(err)
	}
	if err := w.Store.save(r); err != nil {
		t.Fatal(err)
	}
	if err := w.Run(context.Background(), r.ID); err != nil {
		t.Fatal(err)
	}
	got, err := w.Store.read(r.ID)
	if err != nil || got.State != "succeeded" || h.stops != 1 || len(h.actions) != 0 {
		t.Fatalf("预编译事务未成功或额外停了业务：%+v %v stops=%d actions=%v", got, err, h.stops, h.actions)
	}
	if credential, err := os.ReadFile(filepath.Join(w.Store.Root, "config", "credentials")); err != nil || string(credential) != "keep-password" {
		t.Fatal("更新未保留凭据")
	}
}

func TestPrecompiledPreflightRejectsLegacyStopAuthorizationAndLowMemory(t *testing.T) {
	w, r, h := resourceFixture(t)
	m := Manager{Store: w.Store, Host: h, Ports: r.OldPorts, Enabled: true}
	input := submitInput{Source: SourceGitHub, Channel: ChannelRelease, ReleaseTag: "v1.2.0", TargetCommit: r.TargetCommit}
	if err := config.AtomicJSON(w.Store.updateCheckPath(input.Channel, input.Source), Update{Repository: panelRepository, Source: input.Source, Channel: input.Channel, ReleaseTag: input.ReleaseTag, Available: true, TargetCommit: input.TargetCommit}); err != nil {
		t.Fatal(err)
	}
	h.available = 64 << 20
	preview, err := m.PreflightUpdate(context.Background(), input)
	if err != nil || preview.BlockedReason == "" || preview.NeedsRelease {
		t.Fatalf("资源不足应拒绝并保留业务：%+v %v", preview, err)
	}
	input.ResourcePlan = &ResourcePlan{PreflightID: preview.ID, Targets: []string{}}
	if _, err := m.resourceTargets(input); err == nil {
		t.Fatal("受阻预检被接受")
	}
	input.ResourcePlan = nil
	h.available = 1202 << 20
	preview, err = m.PreflightUpdate(context.Background(), input)
	if err != nil {
		t.Fatal(err)
	}
	var record resourcePreflightRecord
	data, _ := os.ReadFile(w.Store.resourcePreflightPath(preview.ID))
	if err := json.Unmarshal(data, &record); err != nil {
		t.Fatal(err)
	}
	record.Delivery = ""
	if err := config.AtomicJSON(w.Store.resourcePreflightPath(preview.ID), record); err != nil {
		t.Fatal(err)
	}
	input.ResourcePlan = &ResourcePlan{PreflightID: preview.ID, Targets: []string{}}
	if _, err := m.resourceTargets(input); err == nil {
		t.Fatal("旧构建授权被用于预编译更新")
	}
}
func TestPrecompiledResourcesAllowTwoGiBHostWithoutStoppingBusiness(t *testing.T) {
	worker, record, host := resourceFixture(t)
	record.UpdateDelivery = PrecompiledDelivery
	record.ResourcePlan = &ResourcePlan{PreflightID: strings.Repeat("e", 32), Targets: []string{}}
	record.ResourceTargets = nil
	host.available = 1202 << 20
	if err := worker.checkBuildResources(context.Background(), &record); err != nil {
		t.Fatal(err)
	}
	if err := worker.prepareBuildResources(context.Background(), &record); err != nil {
		t.Fatal(err)
	}
	if host.stops != 0 || len(host.actions) != 0 {
		t.Fatal("预编译准备停止了业务")
	}
	host.available = 64 << 20
	if err := worker.prepareBuildResources(context.Background(), &record); err == nil {
		t.Fatal("内存极低应拒绝并保留业务")
	}
	if host.stops != 0 || len(host.actions) != 0 {
		t.Fatal("资源不足时扩大了停机范围")
	}
}
