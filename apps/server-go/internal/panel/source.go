package panel

import (
	"archive/tar"
	"bufio"
	"compress/gzip"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path"
	"path/filepath"
	"strconv"
	"strings"
	"time"
)

type GitHubSource struct {
	Client *http.Client
	API    string
}

var errGitHubNotFound = errors.New("更新仓库尚未公开或目标版本不存在")

// DefaultSource 只代表面板未指定来源时的兼容默认值。实际更新请求会在
// CheckFrom 中固定为 GitHub 或 Gitee，不再合并两个站点的结果，也不自动换源。
func DefaultSource() Source { return GitHubSource{} }

// errSourceNotArchive 表示 HTTP 状态正常但正文不是 gzip 归档，例如代理返回了网页。
var errSourceNotArchive = errors.New("下载内容不是 gzip 归档")

func (s GitHubSource) client() *http.Client {
	if s.Client != nil {
		return s.Client
	}
	return &http.Client{Timeout: 10 * time.Minute, CheckRedirect: func(r *http.Request, via []*http.Request) error {
		if len(via) > 5 || r.URL.Scheme != "https" || (r.URL.Host != "api.github.com" && r.URL.Host != "github.com" && r.URL.Host != "codeload.github.com" && r.URL.Host != "release-assets.githubusercontent.com" && r.URL.Host != "objects.githubusercontent.com") {
			return fmt.Errorf("源码下载重定向地址不允许")
		}
		return nil
	}}
}
func (s GitHubSource) api() string {
	if s.API != "" {
		return s.API
	}
	return "https://api.github.com"
}
func (s GitHubSource) get(ctx context.Context, endpoint string) (*http.Response, error) {
	r, err := http.NewRequestWithContext(ctx, "GET", endpoint, nil)
	if err != nil {
		return nil, err
	}
	r.Header.Set("Accept", "application/vnd.github+json")
	r.Header.Set("User-Agent", "Elysian-panel-updater")
	response, err := s.client().Do(r)
	if err != nil {
		return nil, fmt.Errorf("%w：GitHub 不可达：%w", errUpstreamUnavailable, err)
	}
	if response.StatusCode != 200 {
		response.Body.Close()
		if response.StatusCode == 404 {
			return nil, errGitHubNotFound
		}
		return nil, fmt.Errorf("%w：GitHub 请求失败：HTTP %d（请检查网络或 API 限额）", errUpstreamUnavailable, response.StatusCode)
	}
	return response, nil
}

// defaultBranch 解析仓库的默认分支，不写死分支名；仅用于区分「仓库可访问但没有
// 正式发版」与「仓库不可访问」的空状态判定。
func (s GitHubSource) defaultBranch(ctx context.Context) (string, error) {
	r, err := s.get(ctx, s.api()+"/repos/"+panelRepository)
	if err != nil {
		return "", err
	}
	defer r.Body.Close()
	var repo struct {
		DefaultBranch string `json:"default_branch"`
	}
	if err = json.NewDecoder(io.LimitReader(r.Body, 1024*1024)).Decode(&repo); err != nil || repo.DefaultBranch == "" {
		return "", fmt.Errorf("GitHub 仓库信息无效")
	}
	return repo.DefaultBranch, nil
}

func (s GitHubSource) Check(ctx context.Context, channel UpdateChannel) (Update, error) {
	channel = normalizeChannel(channel)
	u := Update{Repository: panelRepository, CurrentCommit: Commit, Channel: channel, Source: SourceGitHub, Delivery: PrecompiledDelivery}
	if !validChannel(channel) {
		return u, fmt.Errorf("更新策略无效")
	}
	target, err := s.findArtifact(ctx, "")
	if err != nil {
		return u, err
	}
	if target.commit == "" {
		u.Message = "上游仓库暂无正式发版"
		return u, nil
	}
	if channel == ChannelRelease {
		u.ReleaseTag = target.release.Tag
	}
	u.Message = target.release.Name
	if u.Message == "" {
		u.Message = target.release.Tag
	}
	u.TargetCommit = target.commit
	u.Available = u.TargetCommit != Commit
	return u, nil
}

// Releases 只列出正式发版，返回版本号、说明与发布时间；不查询默认分支提交。
func (s GitHubSource) Releases(ctx context.Context, limit int) ([]ReleaseLog, error) {
	if limit < 1 || limit > 100 {
		limit = 30
	}
	releases := make([]ReleaseLog, 0, limit)
	for page := 1; page <= 100 && len(releases) < limit; page++ {
		result, err := s.listReleases(ctx, page)
		if err != nil {
			return nil, err
		}
		for _, item := range result {
			if !item.formal() {
				continue
			}
			var published *time.Time
			if item.PublishedAt != nil && !item.PublishedAt.IsZero() {
				value := item.PublishedAt.UTC()
				published = &value
			} else if item.CreatedAt != nil && !item.CreatedAt.IsZero() {
				value := item.CreatedAt.UTC()
				published = &value
			}
			releases = append(releases, ReleaseLog{Tag: item.Tag, Notes: item.Body, Time: published})
			if len(releases) == limit {
				break
			}
		}
		if len(result) < 100 {
			break
		}
	}
	return releases, nil
}

type githubRelease struct {
	Tag         string         `json:"tag_name"`
	Name        string         `json:"name"`
	Body        string         `json:"body"`
	Draft       *bool          `json:"draft"`
	Prerelease  *bool          `json:"prerelease"`
	PublishedAt *time.Time     `json:"published_at"`
	CreatedAt   *time.Time     `json:"created_at"`
	Assets      []releaseAsset `json:"assets"`
}

func (r githubRelease) formal() bool {
	return strings.HasPrefix(r.Tag, "v") && len(r.Tag) <= 1024 &&
		r.Draft != nil && !*r.Draft && r.Prerelease != nil && !*r.Prerelease
}

// 使用 GitHub 标记的 latest 正式发版，不按标签字典序排序，也不把 target_commitish 当作版本。
func (s GitHubSource) latestRelease(ctx context.Context) (githubRelease, error) {
	var release githubRelease
	r, err := s.get(ctx, s.api()+"/repos/"+panelRepository+"/releases/latest")
	if errors.Is(err, errGitHubNotFound) {
		// 仓库可访问但没有正式发版属于空状态；私有或不存在的仓库仍报告错误。
		if _, repoErr := s.defaultBranch(ctx); repoErr != nil {
			return release, repoErr
		}
		return release, nil
	}
	if err != nil {
		return release, err
	}
	defer r.Body.Close()
	if err = json.NewDecoder(io.LimitReader(r.Body, 2<<20)).Decode(&release); err != nil || !release.formal() {
		return githubRelease{}, fmt.Errorf("GitHub 正式发版信息无效")
	}
	return release, nil
}

func (s GitHubSource) listReleases(ctx context.Context, page int) ([]githubRelease, error) {
	endpoint := s.api() + "/repos/" + panelRepository + "/releases?per_page=100&page=" + strconv.Itoa(page)
	r, err := s.get(ctx, endpoint)
	if err != nil {
		return nil, err
	}
	defer r.Body.Close()
	var releases []githubRelease
	const maxReleasePageBytes = 16 << 20
	data, readErr := io.ReadAll(io.LimitReader(r.Body, maxReleasePageBytes+1))
	if readErr != nil || len(data) > maxReleasePageBytes {
		return nil, errors.New("GitHub 发布列表超过读取上限")
	}
	if err = json.Unmarshal(data, &releases); err != nil || releases == nil {
		return nil, errors.New("GitHub 发布列表无效")
	}
	return releases, nil
}

// 精确读取 tags 引用，兼容轻量标签和附注标签，最终只接受完整 commit SHA。
func (s GitHubSource) tagCommit(ctx context.Context, tag string) (string, error) {
	endpoint := s.api() + "/repos/" + panelRepository + "/git/ref/tags/" + url.PathEscape(tag)
	for depth := 0; depth < 8; depth++ {
		r, err := s.get(ctx, endpoint)
		if err != nil {
			return "", err
		}
		var result struct {
			Object struct {
				Type string `json:"type"`
				SHA  string `json:"sha"`
			} `json:"object"`
		}
		err = json.NewDecoder(io.LimitReader(r.Body, 1024*1024)).Decode(&result)
		r.Body.Close()
		if err != nil || !commitPattern.MatchString(result.Object.SHA) {
			return "", fmt.Errorf("发版标签对应的提交无效")
		}
		switch result.Object.Type {
		case "commit":
			return result.Object.SHA, nil
		case "tag":
			endpoint = s.api() + "/repos/" + panelRepository + "/git/tags/" + result.Object.SHA
		default:
			return "", fmt.Errorf("发版标签未指向提交")
		}
	}
	return "", fmt.Errorf("发版标签嵌套过深")
}

func extractSource(reader io.Reader, destination string) error {
	buffered := bufio.NewReader(reader)
	if magic, err := buffered.Peek(2); err != nil || magic[0] != 0x1f || magic[1] != 0x8b {
		return errSourceNotArchive
	}
	z, err := gzip.NewReader(buffered)
	if err != nil {
		return fmt.Errorf("源码归档无效：%w", err)
	}
	defer z.Close()
	t := tar.NewReader(z)
	var total int64
	count := 0
	prefix := ""
	if err = os.MkdirAll(destination, 0700); err != nil {
		return err
	}
	for {
		h, err := t.Next()
		if err == io.EOF {
			_, err = io.Copy(io.Discard, z)
			return err
		}
		if err != nil {
			return err
		}
		count++
		total += h.Size
		if count > 50000 || h.Size < 0 || total > 1024*1024*1024 {
			return fmt.Errorf("源码归档超过文件或大小限制")
		}
		// GitHub tarball 的 PAX 全局头是归档元数据，不参与源码根目录判断或落盘。
		if h.Typeflag == tar.TypeXGlobalHeader {
			continue
		}
		if path.IsAbs(h.Name) || strings.Contains(h.Name, "\\") {
			return fmt.Errorf("源码归档包含非法路径")
		}
		for _, part := range strings.Split(h.Name, "/") {
			if part == ".." {
				return fmt.Errorf("源码归档包含目录越界")
			}
		}
		parts := strings.SplitN(path.Clean(h.Name), "/", 2)
		if prefix == "" {
			prefix = parts[0]
		}
		if prefix != parts[0] {
			return fmt.Errorf("源码归档包含多个根目录")
		}
		if len(parts) < 2 {
			if h.Typeflag != tar.TypeDir {
				return fmt.Errorf("源码根目录无效")
			}
			continue
		}
		name := filepath.Join(destination, filepath.FromSlash(parts[1]))
		switch h.Typeflag {
		case tar.TypeDir:
			err = os.MkdirAll(name, 0700)
		case tar.TypeReg, tar.TypeRegA:
			if err = os.MkdirAll(filepath.Dir(name), 0700); err != nil {
				return err
			}
			var f *os.File
			f, err = os.OpenFile(name, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
			if err != nil {
				return err
			}
			_, err = io.CopyN(f, t, h.Size)
			e := f.Close()
			if err == nil {
				err = e
			}
		default:
			return fmt.Errorf("源码归档不允许链接或特殊文件")
		}
		if err != nil {
			return err
		}
	}
}

const maxSourceArchive = int64(1 << 30)

// downloadSourceArchive 保持源码下载与预编译包一样的总时限和空闲保护，解包时
// 复用 extractSource 的根目录、路径遍历、链接和大小门禁。
func downloadSourceArchive(ctx context.Context, client *http.Client, source, address, destination, sha string) error {
	ctx, cancelBudget := context.WithTimeout(ctx, releaseDownloadTimeout)
	defer cancelBudget()
	ctx, cancel := context.WithCancelCause(ctx)
	defer cancel(nil)
	idle := time.AfterFunc(releaseDownloadIdleTimeout, func() { cancel(errReleaseDownloadIdle) })
	defer idle.Stop()
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, address, nil)
	if err != nil {
		return err
	}
	req.Header.Set("User-Agent", "Elysian-panel-updater")
	response, err := client.Do(req)
	if err != nil {
		if cause := context.Cause(ctx); cause != nil {
			return fmt.Errorf("%s 源码下载失败：%w", source, cause)
		}
		return fmt.Errorf("%s 源码下载失败：%w", source, err)
	}
	defer response.Body.Close()
	if response.StatusCode != http.StatusOK {
		return fmt.Errorf("%s 源码下载失败：HTTP %d", source, response.StatusCode)
	}
	if response.ContentLength > maxSourceArchive {
		return fmt.Errorf("%s 源码归档超过 1 GiB 限制", source)
	}
	archive, err := os.CreateTemp(filepath.Dir(destination), "source-*.tar.gz")
	if err != nil {
		return err
	}
	archiveName := archive.Name()
	defer os.Remove(archiveName)
	defer archive.Close()
	knownSize := response.ContentLength > 0
	var writer io.Writer = archive
	var progress *releaseProgressWriter
	if reporter, ok := ctx.Value(downloadProgressKey{}).(downloadReporter); ok && knownSize {
		progress = &releaseProgressWriter{writer: archive, value: downloadProgress{FileName: "source.tar.gz", TotalBytes: response.ContentLength}, started: time.Now(), report: reporter}
		writer = progress
		if err = progress.publish("downloading", true); err != nil {
			return err
		}
	}
	_, err = io.Copy(writer, io.LimitReader(downloadActivityReader{response.Body, idle}, maxSourceArchive+1))
	idle.Stop()
	if err != nil {
		cause := context.Cause(ctx)
		if cause == nil {
			cause = err
		}
		return fmt.Errorf("%s 源码下载中断：%w", source, cause)
	}
	if info, statErr := archive.Stat(); statErr != nil || info.Size() <= 0 || info.Size() > maxSourceArchive || knownSize && info.Size() != response.ContentLength {
		return fmt.Errorf("%s 源码归档大小无效", source)
	}
	if progress != nil {
		if err = progress.publish("verifying", true); err != nil {
			return err
		}
	}
	if _, err = archive.Seek(0, io.SeekStart); err != nil {
		return err
	}
	if err = extractSource(archive, destination); err != nil {
		return fmt.Errorf("%s 源码归档解包失败：%w", source, err)
	}
	for _, required := range []string{"package.json", "bun.lock", "apps/server-go/go.mod", "scripts/build-release.sh", "scripts/package-release.mjs"} {
		info, statErr := os.Stat(filepath.Join(destination, filepath.FromSlash(required)))
		if statErr != nil || !info.Mode().IsRegular() {
			return fmt.Errorf("源码归档缺少构建文件：%s", required)
		}
	}
	_ = sha // 提交身份已经由调用方通过标签 API 核实
	if progress != nil {
		if err = progress.publish("ready", true); err != nil {
			return err
		}
	}
	return nil
}
