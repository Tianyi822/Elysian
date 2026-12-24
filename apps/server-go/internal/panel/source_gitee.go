package panel

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"runtime"
	"strconv"
	"strings"
	"time"
)

const GiteeRepository = "Chentyit/Elysian"

var errGiteeNotFound = errors.New("Gitee 版本或附件不存在")
var errGiteeNotReady = errors.New("Gitee 双架构预编译安装包尚未就绪，请等待流水线完成后重试")

type GiteeSource struct {
	Client *http.Client
	API    string
}

func (s GiteeSource) client() *http.Client {
	if s.Client != nil {
		return s.Client
	}
	return &http.Client{Timeout: 10 * time.Minute, CheckRedirect: func(r *http.Request, via []*http.Request) error {
		if len(via) > 5 || r.URL.Scheme != "https" || r.URL.User != nil || r.URL.Host != "gitee.com" && r.URL.Host != "foruda.gitee.com" {
			return errors.New("Gitee 安装包重定向地址不允许")
		}
		return nil
	}}
}
func (s GiteeSource) api() string {
	if s.API != "" {
		return s.API
	}
	return "https://gitee.com/api/v5"
}
func (s GiteeSource) get(ctx context.Context, address string) (*http.Response, error) {
	r, err := http.NewRequestWithContext(ctx, "GET", address, nil)
	if err != nil {
		return nil, err
	}
	r.Header.Set("User-Agent", "Elysian-panel-updater")
	r.Header.Set("Accept", "application/json")
	response, err := s.client().Do(r)
	if err != nil {
		return nil, fmt.Errorf("%w：Gitee 不可达：%w", errUpstreamUnavailable, err)
	}
	if response.StatusCode != 200 {
		response.Body.Close()
		if response.StatusCode == 404 {
			return nil, errGiteeNotFound
		}
		return nil, fmt.Errorf("%w：Gitee 请求失败：HTTP %d（请检查网络或 API 限额）", errUpstreamUnavailable, response.StatusCode)
	}
	return response, nil
}
func (s GiteeSource) json(ctx context.Context, address string, target any, limit int64) error {
	r, err := s.get(ctx, address)
	if err != nil {
		return err
	}
	defer r.Body.Close()
	data, err := io.ReadAll(io.LimitReader(r.Body, limit+1))
	if err != nil {
		return err
	}
	if int64(len(data)) > limit {
		return errors.New("Gitee 元数据过大")
	}
	if err = json.Unmarshal(data, target); err != nil {
		return errors.New("Gitee 元数据无效")
	}
	return nil
}
func (s GiteeSource) endpoint(path string) string {
	return s.api() + "/repos/" + GiteeRepository + path
}

type giteeRelease struct {
	ID         int64      `json:"id"`
	Tag        string     `json:"tag_name"`
	Name       string     `json:"name"`
	Body       string     `json:"body"`
	Prerelease *bool      `json:"prerelease"`
	CreatedAt  *time.Time `json:"created_at"`
}

func (s GiteeSource) release(ctx context.Context, tag string) (giteeRelease, error) {
	var release giteeRelease
	err := s.json(ctx, s.endpoint("/releases/tags/"+url.PathEscape(tag)), &release, 2<<20)
	if err == nil && (release.ID <= 0 || release.Tag != tag || release.Prerelease == nil) {
		err = errors.New("Gitee 发版信息无效")
	}
	return release, err
}
func (s GiteeSource) tagCommit(ctx context.Context, tag string) (string, error) {
	// Gitee 的 tags API 直接返回剥离附注标签后的 commit；不把可变 target_commitish 当 SHA。
	for page := 1; page <= 100; page++ {
		var tags []struct {
			Name   string `json:"name"`
			Commit struct {
				SHA string `json:"sha"`
			} `json:"commit"`
		}
		if err := s.json(ctx, s.endpoint("/tags?per_page=100&page="+strconv.Itoa(page)), &tags, 4<<20); err != nil {
			return "", err
		}
		for _, entry := range tags {
			if entry.Name == tag {
				if !commitPattern.MatchString(entry.Commit.SHA) {
					return "", errors.New("Gitee 标签提交无效")
				}
				return entry.Commit.SHA, nil
			}
		}
		if len(tags) < 100 {
			break
		}
	}
	return "", errors.New("Gitee 发版标签不存在或超出查询范围")
}
func (s GiteeSource) artifact(ctx context.Context, sha string) (releaseAsset, error) {
	if !commitPattern.MatchString(sha) || runtime.GOOS != "linux" || runtime.GOARCH != "amd64" && runtime.GOARCH != "arm64" {
		return releaseAsset{}, errors.New("预编译更新仅支持 Linux amd64／arm64 和完整提交")
	}
	release, err := s.findRelease(ctx, sha)
	if err != nil {
		return releaseAsset{}, err
	}
	assets, index, err := s.ready(ctx, release.Tag, sha)
	if err != nil {
		return releaseAsset{}, err
	}
	item := index.Artifacts[runtime.GOARCH]
	asset := assets[item.Name]
	asset.Digest = "sha256:" + item.SHA256
	return asset, nil
}

// findRelease 通过正式标签解析现有的仅 SHA 下载契约。
func (s GiteeSource) findRelease(ctx context.Context, sha string) (giteeRelease, error) {
	for page := 1; page <= 100; page++ {
		var releases []giteeRelease
		if err := s.json(ctx, s.endpoint("/releases?direction=desc&per_page=100&page="+strconv.Itoa(page)), &releases, 4<<20); err != nil {
			return giteeRelease{}, err
		}
		for _, release := range releases {
			if release.Prerelease == nil || *release.Prerelease || !strings.HasPrefix(release.Tag, "v") {
				continue
			}
			commit, err := s.tagCommit(ctx, release.Tag)
			if err != nil {
				return giteeRelease{}, err
			}
			if commit != sha {
				continue
			}
			if _, _, err = s.ready(ctx, release.Tag, sha); errors.Is(err, errGiteeNotReady) {
				if !strings.Contains(release.Body, "<!-- elysian-source/") {
					continue
				}
				if err = s.verifySource(ctx, release.Tag, sha); err != nil {
					return giteeRelease{}, err
				}
			} else if err != nil {
				return giteeRelease{}, err
			}
			return release, nil
		}
		if len(releases) < 100 {
			break
		}
	}
	return giteeRelease{}, errGiteeNotReady
}
func (s GiteeSource) ready(ctx context.Context, tag, sha string) (map[string]releaseAsset, releaseIndex, error) {
	var index releaseIndex
	release, err := s.release(ctx, tag)
	if err != nil {
		return nil, index, err
	}
	if !strings.HasPrefix(tag, "v") || *release.Prerelease {
		return nil, index, errors.New("Gitee 更新仅接受正式 v* 发行版")
	}
	var entries []releaseAsset
	if err = s.json(ctx, s.endpoint(fmt.Sprintf("/releases/%d/attach_files?per_page=100", release.ID)), &entries, 2<<20); err != nil {
		return nil, index, err
	}
	assets := map[string]releaseAsset{}
	for _, entry := range entries {
		if _, exists := assets[entry.Name]; exists || entry.Name == "" {
			return nil, index, errors.New("Gitee 安装包附件名称无效或重名")
		}
		assets[entry.Name] = entry
	}
	marker, indexed := assets["release-index.json"]
	base := "https://gitee.com/" + GiteeRepository + "/releases/download/" + url.PathEscape(tag) + "/"
	if !indexed {
		// 手动上传可省略索引。提交来自标签，解包时再与 release.json 比对。
		index = releaseIndex{Schema: releaseIndexSchema, Repository: panelRepository, Commit: sha, OS: "linux", Artifacts: map[string]indexedArtifact{}}
	} else {
		if marker.URL != base+marker.Name || marker.Size <= 0 || marker.Size > 64<<10 {
			return nil, index, errors.New("Gitee 发布索引地址或大小无效")
		}
		if err = s.json(ctx, marker.URL, &index, 64<<10); err != nil {
			return nil, index, err
		}
		if index.Schema != releaseIndexSchema || index.Repository != panelRepository || index.Commit != sha || index.OS != "linux" || len(index.Artifacts) != 2 {
			return nil, index, errors.New("Gitee 发布索引身份无效")
		}
	}
	for _, arch := range []string{"amd64", "arm64"} {
		item := index.Artifacts[arch]
		name := "elysian-linux-" + arch + ".tar.gz"
		asset, found := assets[name]
		checksum, hasChecksum := assets[name+".sha256"]
		if !found || !hasChecksum {
			return nil, index, errGiteeNotReady
		}
		if asset.Size <= 0 || asset.Size > 100000000 || asset.URL != base+name || checksum.URL != base+name+".sha256" || checksum.Size <= 0 || checksum.Size > 1024 {
			return nil, index, errors.New("Gitee 安装包或校验文件的地址或大小无效")
		}
		if !indexed {
			digest, err := s.manualChecksum(ctx, name, checksum)
			if err != nil {
				return nil, index, err
			}
			index.Artifacts[arch] = indexedArtifact{Name: name, Size: asset.Size, SHA256: digest}
		} else if item.Name != name || !validReleaseDigest("sha256:"+item.SHA256) || asset.Size != item.Size {
			return nil, index, errors.New("Gitee 安装包与发布索引不一致")
		}
	}
	resolved, err := s.tagCommit(ctx, tag)
	if err != nil {
		return nil, index, err
	}
	if resolved != sha {
		return nil, index, errors.New("Gitee 发版标签与提交不一致")
	}
	return assets, index, nil
}

func (s GiteeSource) manualChecksum(ctx context.Context, name string, asset releaseAsset) (string, error) {
	response, err := s.get(ctx, asset.URL)
	if err != nil {
		return "", err
	}
	defer response.Body.Close()
	body, err := io.ReadAll(io.LimitReader(response.Body, 1025))
	if err != nil {
		return "", err
	}
	if int64(len(body)) != asset.Size || len(body) > 1024 {
		return "", errors.New("Gitee 校验文件大小无效")
	}
	line := string(body)
	fields := strings.Split(line, "  ")
	if len(fields) != 2 || fields[1] != name+"\n" || !validReleaseDigest("sha256:"+fields[0]) {
		return "", errors.New("Gitee 校验文件内容无效")
	}
	return fields[0], nil
}

func (s GiteeSource) Check(ctx context.Context, channel UpdateChannel) (Update, error) {
	channel = normalizeChannel(channel)
	u := Update{Repository: panelRepository, CurrentCommit: Commit, Channel: channel, Source: SourceGitee, Delivery: PrecompiledDelivery}
	if !validChannel(channel) {
		return u, errors.New("更新策略无效")
	}
	// 只接受已验证的安装包或明确标记的正式源码发行版。
	for page := 1; page <= 100; page++ {
		var releases []giteeRelease
		if err := s.json(ctx, s.endpoint("/releases?direction=desc&per_page=100&page="+strconv.Itoa(page)), &releases, 4<<20); err != nil {
			return u, err
		}
		for _, release := range releases {
			if release.Prerelease == nil || *release.Prerelease || !strings.HasPrefix(release.Tag, "v") {
				continue
			}
			sha, err := s.tagCommit(ctx, release.Tag)
			if err != nil {
				return u, err
			}
			if _, _, err = s.ready(ctx, release.Tag, sha); errors.Is(err, errGiteeNotReady) {
				if !strings.Contains(release.Body, "<!-- elysian-source/") {
					continue
				}
				if err = s.verifySource(ctx, release.Tag, sha); err != nil {
					return u, err
				}
				u.Delivery = SourceDelivery
			} else if err != nil {
				return u, err
			} else {
				u.Delivery = PrecompiledDelivery
			}
			u.TargetCommit = sha
			u.Message = release.Name
			if channel == ChannelRelease {
				u.ReleaseTag = release.Tag
			}
			u.Available = u.TargetCommit != Commit
			return u, nil
		}
		if len(releases) < 100 {
			break
		}
	}
	if channel == ChannelRelease {
		u.Message = "上游仓库暂无正式发版"
		return u, nil
	}
	return u, errors.New("暂无已发布的 Gitee 预编译安装包；仅 v* 标签触发构建")
}
func (s GiteeSource) Releases(ctx context.Context, limit int) ([]ReleaseLog, error) {
	if limit < 1 || limit > 100 {
		limit = 30
	}
	result := make([]ReleaseLog, 0, limit)
	for page := 1; page <= 100; page++ {
		var rows []giteeRelease
		if err := s.json(ctx, s.endpoint("/releases?direction=desc&per_page=100&page="+strconv.Itoa(page)), &rows, 4<<20); err != nil {
			return nil, err
		}
		for _, release := range rows {
			if release.Prerelease == nil || *release.Prerelease || !strings.HasPrefix(release.Tag, "v") || len(release.Tag) > 1024 {
				continue
			}
			var published *time.Time
			if release.CreatedAt != nil && !release.CreatedAt.IsZero() {
				value := release.CreatedAt.UTC()
				published = &value
			}
			result = append(result, ReleaseLog{Source: SourceGitee, Tag: release.Tag, Notes: release.Body, Time: published})
			if len(result) == limit {
				return result, nil
			}
		}
		if len(rows) < 100 {
			break
		}
	}
	return result, nil
}
func (s GiteeSource) Download(ctx context.Context, sha, destination string) error {
	asset, err := s.artifact(ctx, sha)
	if err != nil {
		return err
	}
	return downloadRelease(ctx, s.client(), "Gitee", asset, sha, destination)
}

// DownloadSource 只用于带有明确源码标记、且标签提交已核对的 Gitee 发行版。
func (s GiteeSource) DownloadSource(ctx context.Context, tag, sha, destination string) error {
	if err := s.verifySource(ctx, tag, sha); err != nil {
		return err
	}
	return downloadSourceArchive(ctx, s.client(), "Gitee", "https://gitee.com/"+GiteeRepository+"/repository/archive/"+url.PathEscape(tag)+".tar.gz", destination, sha)
}
