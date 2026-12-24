package panel

import (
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
)

type giteeTransport struct{ address *url.URL }

func (r giteeTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	copy := req.Clone(req.Context())
	if copy.URL.Host == "gitee.com" {
		copy.URL.Scheme = r.address.Scheme
		copy.URL.Host = r.address.Host
	}
	return http.DefaultTransport.RoundTrip(copy)
}

func giteeFixture(t *testing.T, change func(*releaseIndex, map[string]releaseAsset)) (GiteeSource, string) {
	t.Helper()
	return giteeFixtureWithNotes(t, "- 正式说明", change)
}

func giteeFixtureWithNotes(t *testing.T, notes string, change func(*releaseIndex, map[string]releaseAsset)) (GiteeSource, string) {
	t.Helper()
	sha := strings.Repeat("a", 40)
	body := releaseArchive(t, sha, runtime.GOARCH, nil)
	sum := sha256.Sum256(body)
	index := releaseIndex{Schema: releaseIndexSchema, Repository: panelRepository, Commit: sha, OS: "linux", Artifacts: map[string]indexedArtifact{}}
	assets := map[string]releaseAsset{}
	base := "https://gitee.com/" + GiteeRepository + "/releases/download/v1.2.0/"
	for _, arch := range []string{"amd64", "arm64"} {
		name := "elysian-linux-" + arch + ".tar.gz"
		index.Artifacts[arch] = indexedArtifact{Name: name, Size: int64(len(body)), SHA256: hex.EncodeToString(sum[:])}
		assets[name] = releaseAsset{Name: name, Size: int64(len(body)), URL: base + name}
		assets[name+".sha256"] = releaseAsset{Name: name + ".sha256", Size: 93, URL: base + name + ".sha256"}
	}
	assets["release-index.json"] = releaseAsset{Name: "release-index.json", Size: 1, URL: base + "release-index.json"}
	if change != nil {
		change(&index, assets)
	}
	encoded, _ := json.Marshal(index)
	if marker, ok := assets["release-index.json"]; ok {
		marker.Size = int64(len(encoded))
		assets[marker.Name] = marker
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case strings.Contains(r.URL.Path, "/releases/download/"):
			if strings.HasSuffix(r.URL.Path, "release-index.json") {
				w.Write(encoded)
			} else if strings.HasSuffix(r.URL.Path, ".sha256") {
				name := strings.TrimSuffix(filepath.Base(r.URL.Path), ".sha256")
				arch := strings.TrimSuffix(strings.TrimPrefix(name, "elysian-linux-"), ".tar.gz")
				item := index.Artifacts[arch]
				w.Write([]byte(item.SHA256 + "  " + item.Name + "\n"))
			} else {
				w.Write(body)
			}
		case strings.HasSuffix(r.URL.Path, "/attach_files"):
			if strings.Contains(r.URL.Path, "/releases/3/") {
				w.Write([]byte(`[]`))
				return
			}
			rows := []releaseAsset{}
			for _, a := range assets {
				rows = append(rows, a)
			}
			json.NewEncoder(w).Encode(rows)
		case strings.HasSuffix(r.URL.Path, "/tags"):
			json.NewEncoder(w).Encode([]any{map[string]any{"name": "v1.2.0", "commit": map[string]string{"sha": sha}}, map[string]any{"name": "v1.3.0", "commit": map[string]string{"sha": strings.Repeat("b", 40)}}})
		case strings.Contains(r.URL.Path, "/releases/tags/"):
			tag := r.URL.Path[strings.LastIndex(r.URL.Path, "/")+1:]
			id := 2
			if tag == "v1.3.0" {
				id = 3
			}
			json.NewEncoder(w).Encode(map[string]any{"id": id, "tag_name": tag, "prerelease": false, "body": notes})
		case strings.HasSuffix(r.URL.Path, "/releases"):
			if r.URL.Query().Get("direction") != "desc" {
				t.Error("Gitee 默认升序，必须指定 desc")
			}
			json.NewEncoder(w).Encode([]any{
				map[string]any{"id": 3, "tag_name": "v1.3.0", "prerelease": false, "body": "待完成", "created_at": "2026-10-05T08:00:00Z"},
				map[string]any{"id": 1, "tag_name": "build-" + sha, "prerelease": true, "body": "预览", "created_at": "2026-10-06T08:00:00Z"},
				map[string]any{"id": 2, "tag_name": "v1.2.0", "name": "正式版", "prerelease": false, "body": notes, "created_at": "2026-10-04T08:00:00Z"},
			})
		default:
			http.NotFound(w, r)
		}
	}))
	t.Cleanup(server.Close)
	address, _ := url.Parse(server.URL)
	return GiteeSource{API: server.URL, Client: &http.Client{Transport: giteeTransport{address}}}, sha
}

func TestGiteePinnedDownloadAndReleaseSelection(t *testing.T) {
	source, sha := giteeFixture(t, nil)
	for _, channel := range []UpdateChannel{ChannelCommit, ChannelRelease} {
		update, err := source.Check(context.Background(), channel)
		if err != nil || update.TargetCommit != sha || update.Source != SourceGitee {
			t.Fatalf("%+v %v", update, err)
		}
		if channel == ChannelRelease && update.ReleaseTag != "v1.2.0" {
			t.Fatal("preview selected as formal release")
		}
	}
	releases, err := source.Releases(context.Background(), 30)
	if err != nil || len(releases) != 2 || releases[0].Tag != "v1.3.0" || releases[1].Tag != "v1.2.0" || releases[1].Notes != "- 正式说明" || releases[1].Time == nil || releases[1].Time.Day() != 4 {
		t.Fatalf("Gitee 发行版列表解析错误：%+v %v", releases, err)
	}
	if err := source.Download(context.Background(), sha, filepath.Join(t.TempDir(), "bundle")); err != nil {
		t.Fatal(err)
	}
}

func TestGiteeManualPackagesWithoutIndex(t *testing.T) {
	source, sha := giteeFixture(t, func(_ *releaseIndex, assets map[string]releaseAsset) {
		delete(assets, "release-index.json")
	})
	m := Manager{Store: Store{Root: t.TempDir()}, Sources: map[UpdateSource]Source{SourceGitee: source}}
	u, err := m.CheckFrom(t.Context(), ChannelRelease, SourceGitee)
	if err != nil || u.Source != SourceGitee || u.Delivery != PrecompiledDelivery || u.TargetCommit != sha || u.ReleaseTag != "v1.2.0" {
		t.Fatalf("未识别人工补发包：%+v %v", u, err)
	}
	if err := downloadPinned(t.Context(), source, u.ReleaseTag, sha, filepath.Join(t.TempDir(), "bundle")); err != nil {
		t.Fatal(err)
	}
}

func TestGiteeSourceReleaseThenManualBackfill(t *testing.T) {
	notes := "<!-- elysian-source/v1 " + strings.Repeat("a", 40) + " -->"
	source, sha := giteeFixtureWithNotes(t, notes, func(_ *releaseIndex, assets map[string]releaseAsset) {
		clear(assets)
	})
	w, _, h := resourceFixture(t)
	gh := &channelSource{}
	m := Manager{Store: w.Store, Enabled: true, Host: h, Source: gh, Sources: map[UpdateSource]Source{SourceGitee: source}}
	update, err := m.CheckFrom(t.Context(), ChannelRelease, SourceGitee)
	if err != nil || update.Delivery != SourceDelivery || update.TargetCommit != sha || len(gh.checked) != 0 {
		t.Fatalf("源码版未绑定 Gitee：%+v %v", update, err)
	}
	input := submitInput{Source: SourceGitee, Channel: ChannelRelease, ReleaseTag: update.ReleaseTag, TargetCommit: sha, Delivery: SourceDelivery}
	preview, err := m.PreflightUpdate(t.Context(), input)
	if err != nil || !preview.NeedsRelease || preview.Memory.RequiredBytes != requiredSourceBuildMemory {
		t.Fatalf("源码版未执行编译资源预检：%+v %v", preview, err)
	}
	// 网页只补附件，不改源码版正文。再次检查应优先使用新包，之前的编译授权失效。
	packages, _ := giteeFixtureWithNotes(t, notes, func(_ *releaseIndex, assets map[string]releaseAsset) {
		delete(assets, "release-index.json")
	})
	m.Sources[SourceGitee] = packages
	update, err = m.CheckFrom(t.Context(), ChannelRelease, SourceGitee)
	if err != nil || update.Delivery != PrecompiledDelivery || update.TargetCommit != sha || len(gh.checked) != 0 {
		t.Fatalf("补包后仍在编译或换源：%+v %v", update, err)
	}
	if m.checkedUpdate(input) == nil {
		t.Fatal("补包后仍允许按旧检查结果编译")
	}
	input.Delivery = PrecompiledDelivery
	preview, err = m.PreflightUpdate(t.Context(), input)
	if err != nil || preview.NeedsRelease || len(preview.Candidates) != 0 || preview.Memory.RequiredBytes != requiredUpdateMemory {
		t.Fatalf("补包后不应要求停止其他业务：%+v %v", preview, err)
	}
}

func TestGiteeSourceMarkerMustMatchTag(t *testing.T) {
	source, _ := giteeFixtureWithNotes(t, "<!-- elysian-source/v1 "+strings.Repeat("b", 40)+" -->", func(_ *releaseIndex, assets map[string]releaseAsset) {
		clear(assets)
	})
	if _, err := source.Check(t.Context(), ChannelRelease); err == nil {
		t.Fatal("源码标记提交与标签不符")
	}
}

func TestGiteeRejectsIncompleteOrInvalidPublishedArtifacts(t *testing.T) {
	for _, name := range []string{"missing-checksum", "wrong-filename", "wrong-digest", "wrong-size", "arch", "commit", "digest", "foreign-url", "size", "content"} {
		t.Run(name, func(t *testing.T) {
			source, sha := giteeFixture(t, func(index *releaseIndex, assets map[string]releaseAsset) {
				switch name {
				case "missing-checksum", "wrong-filename", "wrong-digest", "wrong-size":
					delete(assets, "release-index.json")
					item := index.Artifacts[runtime.GOARCH]
					checksum := assets[item.Name+".sha256"]
					switch name {
					case "missing-checksum":
						delete(assets, checksum.Name)
					case "wrong-filename":
						item.Name = strings.Repeat("x", len(item.Name))
					case "wrong-digest":
						item.SHA256 = strings.Repeat("0", 64)
					case "wrong-size":
						checksum.Size++
						assets[checksum.Name] = checksum
					}
					index.Artifacts[runtime.GOARCH] = item
				case "arch":
					delete(assets, "elysian-linux-arm64.tar.gz")
				case "commit":
					index.Commit = strings.Repeat("b", 40)
				case "digest":
					item := index.Artifacts["amd64"]
					item.SHA256 = "not-a-digest"
					index.Artifacts["amd64"] = item
				case "foreign-url":
					item := assets["release-index.json"]
					item.URL = "https://example.com/index"
					assets[item.Name] = item
				case "size":
					item := index.Artifacts["arm64"]
					item.Size++
					index.Artifacts["arm64"] = item
				case "content":
					item := index.Artifacts[runtime.GOARCH]
					item.SHA256 = strings.Repeat("0", 64)
					index.Artifacts[runtime.GOARCH] = item
				}
			})
			if err := source.Download(context.Background(), sha, filepath.Join(t.TempDir(), "bundle")); err == nil {
				t.Fatal("invalid release accepted")
			}
		})
	}
}

func TestGiteeIncompletePackageIsReportedAsNotReady(t *testing.T) {
	source, sha := giteeFixture(t, func(index *releaseIndex, assets map[string]releaseAsset) {
		delete(assets, "elysian-linux-arm64.tar.gz")
		delete(assets, "elysian-linux-arm64.tar.gz.sha256")
		_ = index
	})
	if _, err := source.artifact(context.Background(), sha); !errors.Is(err, errGiteeNotReady) {
		t.Fatalf("missing package should remain retryable, got %v", err)
	}
}

func TestGiteeRoutesAndTasksKeepExactSource(t *testing.T) {
	w, original, h := setupWorker(t, "update")
	gh, gt := &channelSource{}, &channelSource{}
	if err := os.Remove(w.Store.taskPath(original.ID)); err != nil {
		t.Fatal(err)
	}
	m := Manager{Store: w.Store, Host: h, Source: gh, Sources: map[UpdateSource]Source{SourceGitee: gt}, Ports: original.OldPorts, Enabled: true, Executable: filepath.Join(w.install(), "releases", "old", "elysian")}
	u, err := m.CheckFrom(context.Background(), ChannelRelease, SourceGitee)
	if err != nil || u.Source != SourceGitee || len(gh.checked) != 0 {
		t.Fatalf("%+v %v", u, err)
	}
	input := submitInput{RequestID: "gitee-source", Source: SourceGitee, Channel: ChannelRelease, ReleaseTag: u.ReleaseTag, TargetCommit: u.TargetCommit}
	task, err := m.Submit(context.Background(), "update", input, "")
	if err != nil || task.UpdateSource != SourceGitee || task.UpdateDelivery != PrecompiledDelivery {
		t.Fatalf("%+v %v", task, err)
	}
	input.Source = SourceGitHub
	if _, err := m.Submit(context.Background(), "update", input, ""); err == nil {
		t.Fatal("request source changed")
	}
}

func TestGiteeExplicitCommitDoesNotAcceptOtherPublishedCommit(t *testing.T) {
	source, _ := giteeFixture(t, nil)
	if _, err := source.findRelease(context.Background(), strings.Repeat("c", 40)); err == nil {
		t.Fatal("an unpublished SHA was accepted")
	}
}
