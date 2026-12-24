package panel

import (
	"context"
	"crypto/sha256"
	"debug/elf"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"time"

	"elysian/server/internal/shared"
)

const PrecompiledDelivery = "precompiled/v1"
const maxReleaseArchive = int64(256 << 20)
const releaseIndexSchema = "elysian-release-index/v1"

const releaseDownloadTimeout = 30 * time.Minute
const releaseDownloadIdleTimeout = 2 * time.Minute

var errReleaseDownloadIdle = errors.New("安装包下载长时间未收到数据")
var errGitHubNotReady = errors.New("GitHub 双架构预编译安装包尚未就绪，请等待 Actions 完成后重新检查")

// 固定清单同时用于摘要验证和版本目录安装，卸载工具随 current 一起更新。
var releaseScripts = []string{"install.sh", "install-release.sh", "uninstall.sh", "tui.sh", "platform-lifecycle.sh", "docker-apt.sh", "install-platform.mjs", "release-download.py", "README-deploy.md"}

func releasePayload() []string {
	files := []string{"elysian", "platform-helper"}
	for _, script := range releaseScripts {
		files = append(files, "scripts/"+script)
	}
	return files
}

type releaseManifest struct {
	Schema     string            `json:"schema"`
	Repository string            `json:"repository"`
	Commit     string            `json:"commit"`
	OS         string            `json:"os"`
	Arch       string            `json:"arch"`
	Files      map[string]string `json:"files"`
}

type releaseAsset struct {
	Name   string `json:"name"`
	URL    string `json:"browser_download_url"`
	Digest string `json:"digest"`
	Size   int64  `json:"size"`
	State  string `json:"state"`
}

type indexedArtifact struct {
	Name   string `json:"name"`
	Size   int64  `json:"size"`
	SHA256 string `json:"sha256"`
}

type releaseIndex struct {
	Schema     string                     `json:"schema"`
	Repository string                     `json:"repository"`
	Commit     string                     `json:"commit"`
	OS         string                     `json:"os"`
	Artifacts  map[string]indexedArtifact `json:"artifacts"`
}

type githubArtifact struct {
	release githubRelease
	commit  string
	asset   releaseAsset
}

// 空提交用于检查最新就绪版本，下载时只接受任务记录的完整提交。
func (s GitHubSource) findArtifact(ctx context.Context, sha string) (githubArtifact, error) {
	var empty githubArtifact
	latest, err := s.latestRelease(ctx)
	if err != nil {
		return empty, err
	}
	seen := make(map[string]bool)
	matched := false
	for page := 0; page <= 100; page++ {
		releases := []githubRelease{latest}
		if page > 0 {
			releases, err = s.listReleases(ctx, page)
			if err != nil {
				return empty, err
			}
		}
		for _, release := range releases {
			if !release.formal() || seen[release.Tag] {
				continue
			}
			seen[release.Tag] = true
			commit, err := s.tagCommit(ctx, release.Tag)
			if err != nil {
				return empty, err
			}
			if sha != "" && commit != sha {
				continue
			}
			matched = true
			asset, err := s.releaseArtifact(ctx, release, commit)
			if errors.Is(err, errGitHubNotReady) {
				continue
			}
			if err != nil {
				return empty, err
			}
			return githubArtifact{release: release, commit: commit, asset: asset}, nil
		}
		if page > 0 && len(releases) < 100 {
			break
		}
	}
	if sha != "" && !matched {
		// 旧提交策略任务可能早于正式标签的要求，继续读取固定提交的历史安装包。
		asset, err := s.legacyArtifact(ctx, sha)
		return githubArtifact{commit: sha, asset: asset}, err
	}
	if matched {
		return empty, errGitHubNotReady
	}
	return empty, nil
}

func (s GitHubSource) releaseArtifact(ctx context.Context, release githubRelease, sha string) (releaseAsset, error) {
	var empty releaseAsset
	assets := make(map[string]releaseAsset, len(release.Assets))
	for _, asset := range release.Assets {
		if _, exists := assets[asset.Name]; asset.Name == "" || exists {
			return empty, errors.New("GitHub 安装包附件名称无效或重名")
		}
		assets[asset.Name] = asset
	}
	marker, ok := assets["release-index.json"]
	if !ok {
		return s.legacyArtifact(ctx, sha)
	}
	base := "https://github.com/" + panelRepository + "/releases/download/" + url.PathEscape(release.Tag) + "/"
	const maxIndexSize = 64 << 10
	if !marker.validGitHubAsset(base+marker.Name, maxIndexSize) {
		return empty, errors.New("GitHub 发布索引地址、大小或 SHA256 摘要无效")
	}
	response, err := s.get(ctx, marker.URL)
	if errors.Is(err, errGitHubNotFound) {
		return empty, errGitHubNotReady
	}
	if err != nil {
		return empty, err
	}
	defer response.Body.Close()
	body, err := io.ReadAll(io.LimitReader(response.Body, maxIndexSize+1))
	if err != nil {
		return empty, err
	}
	digest := sha256.Sum256(body)
	if int64(len(body)) != marker.Size || marker.Digest != "sha256:"+hex.EncodeToString(digest[:]) {
		return empty, errors.New("GitHub 发布索引大小或 SHA256 校验失败")
	}
	var index releaseIndex
	if json.Unmarshal(body, &index) != nil || index.Schema != releaseIndexSchema || index.Repository != panelRepository ||
		index.Commit != sha || index.OS != "linux" || len(index.Artifacts) != 2 {
		return empty, errors.New("GitHub 发布索引身份无效")
	}
	for _, arch := range []string{"amd64", "arm64"} {
		item := index.Artifacts[arch]
		name := "elysian-linux-" + arch + ".tar.gz"
		asset, hasAsset := assets[name]
		checksum, hasChecksum := assets[name+".sha256"]
		if !hasAsset || !hasChecksum {
			return empty, errGitHubNotReady
		}
		checksumBody := item.SHA256 + "  " + name + "\n"
		checksumDigest := sha256.Sum256([]byte(checksumBody))
		if item.Name != name || !asset.validGitHubAsset(base+name, maxReleaseArchive) || item.Size != asset.Size ||
			asset.Digest != "sha256:"+item.SHA256 || !checksum.validGitHubAsset(base+checksum.Name, 1024) ||
			checksum.Size != int64(len(checksumBody)) || checksum.Digest != "sha256:"+hex.EncodeToString(checksumDigest[:]) {
			return empty, errors.New("GitHub 安装包或校验文件与发布索引不一致")
		}
	}
	resolved, err := s.tagCommit(ctx, release.Tag)
	if err != nil {
		return empty, err
	}
	if resolved != sha {
		return empty, errors.New("GitHub 发版标签与提交不一致")
	}
	return assets[index.Artifacts[runtime.GOARCH].Name], nil
}

func (s GitHubSource) legacyArtifact(ctx context.Context, sha string) (releaseAsset, error) {
	var empty releaseAsset
	tag := "build-" + sha
	response, err := s.get(ctx, s.api()+"/repos/"+panelRepository+"/releases/tags/"+tag)
	if errors.Is(err, errGitHubNotFound) {
		return empty, errGitHubNotReady
	}
	if err != nil {
		return empty, fmt.Errorf("目标提交的 GitHub 预编译安装包尚未就绪或不可达，请稍后重新检查：%w", err)
	}
	defer response.Body.Close()
	var release struct {
		Tag    string         `json:"tag_name"`
		Draft  bool           `json:"draft"`
		Assets []releaseAsset `json:"assets"`
	}
	if err = json.NewDecoder(io.LimitReader(response.Body, 2<<20)).Decode(&release); err != nil || release.Tag != tag || release.Draft {
		return empty, fmt.Errorf("GitHub 预编译版本信息无效")
	}
	name := "elysian-linux-" + runtime.GOARCH + ".tar.gz"
	for _, asset := range release.Assets {
		if asset.Name != name {
			continue
		}
		expected := "https://github.com/" + panelRepository + "/releases/download/" + tag + "/" + name
		if !asset.validGitHubAsset(expected, maxReleaseArchive) {
			return empty, fmt.Errorf("GitHub 安装包地址、大小或 SHA256 摘要无效")
		}
		return asset, nil
	}
	return empty, fmt.Errorf("目标提交尚未发布 %s 安装包，请等待 GitHub Actions 完成后重新检查", runtime.GOARCH)
}

func (a releaseAsset) validGitHubAsset(address string, sizeLimit int64) bool {
	return a.URL == address && a.State == "uploaded" && a.Size > 0 && a.Size <= sizeLimit && validReleaseDigest(a.Digest)
}

func validReleaseDigest(value string) bool {
	if !strings.HasPrefix(value, "sha256:") {
		return false
	}
	digest, err := hex.DecodeString(strings.TrimPrefix(value, "sha256:"))
	return err == nil && len(digest) == sha256.Size && value == strings.ToLower(value)
}

// Download 只下载固定 SHA 的预编译包，不回退为服务器源码构建。
func (s GitHubSource) Download(ctx context.Context, sha, destination string) error {
	if !commitPattern.MatchString(sha) || runtime.GOOS != "linux" || (runtime.GOARCH != "amd64" && runtime.GOARCH != "arm64") {
		return errors.New("预编译更新仅支持 Linux amd64／arm64 和完整提交")
	}
	target, err := s.findArtifact(ctx, sha)
	if err != nil {
		return err
	}
	return downloadRelease(ctx, s.client(), "GitHub", target.asset, sha, destination)
}

// DownloadSource 只用于已经由自动来源选择确认的源码交付任务。
func (s GitHubSource) DownloadSource(ctx context.Context, tag, sha, destination string) error {
	if !safeReleaseTag.MatchString(tag) || !commitPattern.MatchString(sha) {
		return errors.New("源码更新目标身份无效")
	}
	resolved, err := s.tagCommit(ctx, tag)
	if err != nil {
		return err
	}
	if resolved != sha {
		return errors.New("GitHub 源码标签与提交不一致")
	}
	return downloadSourceArchive(ctx, s.client(), "GitHub", "https://github.com/"+panelRepository+"/archive/refs/tags/"+url.PathEscape(tag)+".tar.gz", destination, sha)
}

// PrepareSourceRelease 使用仓库内正式构建脚本生成当前架构的安装目录，再沿用
// 预编译包相同的 release.json、文件摘要、ELF 架构和 release-info 校验。
func (h SystemHost) PrepareSourceRelease(ctx context.Context, source, sha, tag, id string) (string, error) {
	if !safeReleaseTag.MatchString(tag) || !commitPattern.MatchString(sha) || !idPattern.MatchString(id) {
		return "", errors.New("源码构建目标身份无效")
	}
	root, err := filepath.Abs(source)
	if err != nil {
		return "", err
	}
	if info, statErr := os.Stat(filepath.Join(root, "scripts", "build-release.sh")); statErr != nil || !info.Mode().IsRegular() {
		return "", errors.New("源码缺少正式构建脚本")
	}
	toolchainScript := filepath.Join(installRoot, "current", "scripts", "install.sh")
	if info, statErr := os.Stat(toolchainScript); statErr != nil || !info.Mode().IsRegular() {
		return "", errors.New("当前安装缺少源码构建工具链准备脚本")
	}
	output := filepath.Join(root, ".elysian-build-output")
	if err = os.RemoveAll(output); err != nil {
		return "", err
	}
	if err = os.MkdirAll(output, 0700); err != nil {
		return "", err
	}
	buildEnv := []string{
		"PATH=/usr/local/go/bin:/usr/local/bin:/usr/local/sbin:/usr/sbin:/usr/bin:/sbin:/bin",
		"LANG=C.UTF-8", "HOME=/var/lib/elysian", "GOMAXPROCS=1", "GOMEMLIMIT=512MiB", "GOFLAGS=-trimpath -p=1",
		"ELYSIAN_RELEASE_TAG=" + tag,
		"GOPROXY=" + envOr("ELYSIAN_GOPROXY", "https://goproxy.cn|https://mirrors.aliyun.com/goproxy/|direct"),
		"BUN_CONFIG_REGISTRY=" + envOr("ELYSIAN_BUN_REGISTRY", "https://registry.npmmirror.com"),
	}
	run := func(name string, args ...string) error {
		cmd := shared.SystemCommandContext(ctx, name, args...)
		cmd.Env = buildEnv
		writer := logWriter{store: h.Store, id: id}
		cmd.Stdout, cmd.Stderr = writer, writer
		if err := cmd.Run(); err != nil {
			if ctx.Err() != nil {
				return fmt.Errorf("源码构建已取消或超时：%w", ctx.Err())
			}
			return fmt.Errorf("源码构建命令 %s 失败：%w", filepath.Base(name), err)
		}
		return nil
	}
	h.Store.appendLog(id, "源码构建先准备锁定工具链 Go 1.27.4 与 Bun 1.4.2，再使用 GOMAXPROCS=1、GOMEMLIMIT=512MiB 串行编译\n")
	if err = run("/bin/bash", toolchainScript, "--prepare-source-build"); err != nil {
		return "", fmt.Errorf("源码构建工具链准备失败：%w", err)
	}
	if err = run("/bin/bash", filepath.Join(root, "scripts", "build-release.sh"), root, output, sha); err != nil {
		return "", err
	}
	if err = run("bun", filepath.Join(root, "scripts", "package-release.mjs"), root, output, sha, runtime.GOARCH); err != nil {
		return "", err
	}
	packageDir := filepath.Join(output, "elysian-linux-"+runtime.GOARCH)
	candidate, err := stageRelease(packageDir, installRoot, sha, id)
	if err != nil {
		return "", err
	}
	raw, err := h.command(ctx, candidate, "release-info")
	if err != nil {
		return "", err
	}
	var info struct {
		DockerFirewall string `json:"dockerFirewall"`
	}
	if err = json.Unmarshal([]byte(raw), &info); err != nil {
		return "", fmt.Errorf("读取源码候选版本发布信息：%w", err)
	}
	if info.DockerFirewall == "v1" {
		if _, err = h.command(ctx, candidate, "docker-firewall-check", h.DockerSocket); err != nil {
			return "", fmt.Errorf("源码候选版本 Docker 防火墙预检未通过：%w", err)
		}
	}
	h.Store.appendLog(id, "源码构建、安装包打包与候选版本校验完成\n")
	return candidate, nil
}

func envOr(name, fallback string) string {
	if value := os.Getenv(name); value != "" {
		return value
	}
	return fallback
}

func downloadRelease(ctx context.Context, client *http.Client, source string, asset releaseAsset, sha, destination string) error {
	ctx, cancelBudget := context.WithTimeout(ctx, releaseDownloadTimeout)
	defer cancelBudget()
	ctx, cancel := context.WithCancelCause(ctx)
	defer cancel(nil)
	idle := time.AfterFunc(releaseDownloadIdleTimeout, func() { cancel(errReleaseDownloadIdle) })
	defer idle.Stop()
	// 元数据请求的客户端超时不应截断仍在接收数据的安装包；传输使用独立总预算及空闲保护。
	downloadClient := *client
	downloadClient.Timeout = 0
	if err := os.MkdirAll(destination, 0700); err != nil {
		return err
	}
	archive, err := os.CreateTemp(filepath.Dir(destination), "release-*.tar.gz")
	if err != nil {
		return err
	}
	defer os.Remove(archive.Name())
	defer archive.Close()
	progress := &releaseProgressWriter{value: downloadProgress{FileName: asset.Name, TotalBytes: asset.Size}, started: time.Now()}
	progress.report, _ = ctx.Value(downloadProgressKey{}).(downloadReporter)
	if err = progress.publish("downloading", true); err != nil {
		return err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, asset.URL, nil)
	if err != nil {
		return err
	}
	req.Header.Set("User-Agent", "Elysian-panel-updater")
	response, err := downloadClient.Do(req)
	if err != nil {
		if cause := context.Cause(ctx); cause != nil {
			return releaseDownloadError(source, cause, 0, asset.Size)
		}
		return fmt.Errorf("%s 安装包下载失败：%w", source, err)
	}
	defer response.Body.Close()
	if response.StatusCode != http.StatusOK {
		return fmt.Errorf("%s 安装包下载失败：HTTP %d", source, response.StatusCode)
	}
	digest := sha256.New()
	progress.writer = io.MultiWriter(archive, digest)
	size, copyErr := io.Copy(progress, io.LimitReader(downloadActivityReader{response.Body, idle}, asset.Size+1))
	idle.Stop()
	if err = progress.publish("downloading", true); err != nil {
		return err
	}
	if copyErr != nil {
		cause := context.Cause(ctx)
		if cause == nil {
			cause = copyErr
		}
		return releaseDownloadError(source, cause, size, asset.Size)
	}
	if size != asset.Size {
		return fmt.Errorf("%s 安装包大小不符（已接收 %d / %d 字节），未切换版本", source, size, asset.Size)
	}
	if err = progress.publish("verifying", true); err != nil {
		return err
	}
	if "sha256:"+hex.EncodeToString(digest.Sum(nil)) != asset.Digest {
		return fmt.Errorf("%s 安装包 SHA256 校验失败（实际 %s，预期 %s），未切换版本", source, hex.EncodeToString(digest.Sum(nil)), strings.TrimPrefix(asset.Digest, "sha256:"))
	}
	if _, err = archive.Seek(0, io.SeekStart); err != nil {
		return err
	}
	if err = extractSource(archive, destination); err != nil {
		return fmt.Errorf("预编译安装包解包失败：%w", err)
	}
	if err = validateRelease(destination, sha); err != nil {
		return err
	}
	return progress.publish("ready", true)
}

func releaseDownloadError(source string, cause error, completed, total int64) error {
	reason := "安装包下载中断或本地写入失败"
	if errors.Is(cause, errReleaseDownloadIdle) {
		reason = "安装包下载连续 2 分钟未收到数据"
	} else if errors.Is(cause, context.DeadlineExceeded) {
		reason = "安装包下载超时"
	} else if errors.Is(cause, context.Canceled) {
		reason = "安装包下载已中止"
	}
	return fmt.Errorf("%s %s（已接收 %d / %d 字节），未切换版本", source, reason, completed, total)
}

func validateRelease(directory, sha string) error {
	manifestFile := filepath.Join(directory, "release.json")
	info, err := os.Lstat(manifestFile)
	if err != nil || !info.Mode().IsRegular() || info.Size() > 64<<10 {
		return fmt.Errorf("安装包缺少有效发布清单")
	}
	data, err := os.ReadFile(manifestFile)
	if err != nil || len(data) > 64<<10 {
		return fmt.Errorf("安装包缺少有效发布清单")
	}
	var manifest releaseManifest
	if err = json.Unmarshal(data, &manifest); err != nil || manifest.Schema != "elysian-release/v1" || manifest.Repository != panelRepository || manifest.Commit != sha || manifest.OS != "linux" || manifest.Arch != runtime.GOARCH {
		return fmt.Errorf("安装包提交、平台或架构与已检查目标不一致")
	}
	machine := elf.EM_X86_64
	if runtime.GOARCH == "arm64" {
		machine = elf.EM_AARCH64
	}
	for _, name := range releasePayload() {
		expected := manifest.Files[name]
		if !validReleaseDigest("sha256:" + expected) {
			return fmt.Errorf("安装包文件摘要缺失：%s", name)
		}
		file := filepath.Join(directory, name)
		info, e := os.Lstat(file)
		if e != nil || !info.Mode().IsRegular() {
			return fmt.Errorf("安装包可执行文件无效：%s", name)
		}
		f, e := os.Open(file)
		if e != nil {
			return e
		}
		hash := sha256.New()
		_, e = io.Copy(hash, f)
		closeErr := f.Close()
		if e != nil || closeErr != nil || hex.EncodeToString(hash.Sum(nil)) != expected {
			return fmt.Errorf("安装包文件 SHA256 校验失败：%s", name)
		}
		if strings.HasPrefix(name, "scripts/") {
			continue
		}
		executable, e := elf.Open(file)
		if e != nil {
			return fmt.Errorf("安装包不是有效 Linux 可执行文件：%s", name)
		}
		valid := executable.Machine == machine && executable.Class == elf.ELFCLASS64 && (executable.Type == elf.ET_EXEC || executable.Type == elf.ET_DYN)
		executable.Close()
		if !valid {
			return fmt.Errorf("安装包可执行文件架构错误：%s", name)
		}
	}
	return nil
}

func stageRelease(directory, install, sha, id string) (string, error) {
	if err := validateRelease(directory, sha); err != nil {
		return "", err
	}
	release := filepath.Join(install, "releases", sha+"-"+id)
	if err := os.MkdirAll(release, 0755); err != nil {
		return "", err
	}
	for _, name := range append(releasePayload(), "release.json") {
		mode := os.FileMode(0755)
		if name == "release.json" || strings.HasPrefix(name, "scripts/") {
			mode = 0644
		}
		if err := os.MkdirAll(filepath.Dir(filepath.Join(release, name)), 0755); err != nil {
			return "", err
		}
		if err := copyRegular(filepath.Join(directory, name), filepath.Join(release, name), mode); err != nil {
			return "", err
		}
	}
	return filepath.Join(release, "elysian"), nil
}
func (h SystemHost) PrepareRelease(ctx context.Context, directory, sha, id string) (string, error) {
	if err := ctx.Err(); err != nil {
		return "", err
	}
	candidate, err := stageRelease(directory, installRoot, sha, id)
	if err != nil {
		return "", err
	}
	raw, err := h.command(ctx, candidate, "release-info")
	if err != nil {
		return "", err
	}
	var info struct{ DockerFirewall string }
	if err := json.Unmarshal([]byte(raw), &info); err != nil {
		return "", fmt.Errorf("读取候选版本发布信息：%w", err)
	}
	if info.DockerFirewall == "v1" {
		if _, err := h.command(ctx, candidate, "docker-firewall-check", h.DockerSocket); err != nil {
			return "", fmt.Errorf("候选版本 Docker 防火墙预检未通过：%w", err)
		}
	}
	h.Store.appendLog(id, "预编译安装包校验完成；服务器无需 Go／Bun 编译\n")
	return candidate, nil
}
