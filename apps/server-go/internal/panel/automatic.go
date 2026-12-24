package panel

import (
	"context"
	"elysian/server/internal/shared"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/url"
	"regexp"
	"runtime"
	"strconv"
	"strings"
	"time"
)

const SourceDelivery = "source/v1"

var errUpstreamUnavailable = errors.New("发行平台暂不可用")
var safeReleaseTag = regexp.MustCompile(`^v[0-9A-Za-z][0-9A-Za-z_.+-]{0,126}$`)

func delivery(value string) string {
	if value == "" {
		return PrecompiledDelivery
	}
	return value
}
func sourceName(s UpdateSource) string {
	if s == SourceGitee {
		return "Gitee"
	}
	return "GitHub"
}

type automaticSource struct {
	github GitHubSource
	gitee  GiteeSource
}

func (m Manager) selectSource(choice UpdateSource) (Source, error) {
	if !validSource(choice) {
		return nil, shared.InvalidRequest("更新来源无效")
	}
	if s := m.Sources[choice]; s != nil {
		return s, nil
	}
	src := m.Source
	if src == nil {
		src = DefaultSource()
	}
	if both, ok := src.(automaticSource); ok {
		switch choice {
		case SourceGitee:
			return both.gitee, nil
		case SourceGitHub:
			return both.github, nil
		}
	}
	return src, nil
}

// 两站共用读取预算，网络异常与内容冲突分开处理。
type upstreamResult[T any] struct {
	value T
	err   error
}

func bothSites[T any](ctx context.Context, a, b func(context.Context) (T, error)) (upstreamResult[T], upstreamResult[T]) {
	ctx, cancel := context.WithTimeout(ctx, 14*time.Second)
	defer cancel()
	first := make(chan upstreamResult[T], 1)
	go func() { v, err := a(ctx); first <- upstreamResult[T]{v, err} }()
	v, err := b(ctx)
	return <-first, upstreamResult[T]{v, err}
}
func (s automaticSource) Releases(ctx context.Context, limit int) ([]ReleaseLog, error) {
	a, b := bothSites(ctx, func(ctx context.Context) ([]ReleaseLog, error) { return s.gitee.Releases(ctx, limit) }, func(ctx context.Context) ([]ReleaseLog, error) { return s.github.Releases(ctx, limit) })
	if a.err != nil && b.err != nil {
		return nil, errors.Join(a.err, b.err)
	}
	return mergeReleases(b.value, a.value, releaseLimit(limit)), nil
}

// 发版标签通常为 vX.Y.Z。补发旧标签不能将正在运行的正式版降级。
func compareVersion(a, b string) int {
	av, bv := strings.Split(strings.TrimPrefix(a, "v"), "."), strings.Split(strings.TrimPrefix(b, "v"), ".")
	if len(av) != 3 || len(bv) != 3 {
		return 0
	}
	result := 0
	for i := range av {
		n, e := strconv.ParseUint(av[i], 10, 32)
		m, f := strconv.ParseUint(bv[i], 10, 32)
		if e != nil || f != nil {
			return 0
		}
		if result == 0 {
			if n < m {
				result = -1
			} else if n > m {
				result = 1
			}
		}
	}
	return result
}
func (s automaticSource) Check(ctx context.Context, channel UpdateChannel) (Update, error) {
	if !validChannel(normalizeChannel(channel)) {
		return Update{}, errors.New("更新策略无效")
	}
	gt, gh := bothSites(ctx, func(ctx context.Context) (Update, error) { return s.gitee.Check(ctx, ChannelRelease) }, func(ctx context.Context) (Update, error) { return s.github.Check(ctx, ChannelRelease) })
	u, err := resolveUpdate(gt, gh)
	if err != nil {
		return Update{}, err
	}
	if compareVersion(u.ReleaseTag, ReleaseTag) < 0 {
		return Update{}, errors.New("上游版本早于当前版本，拒绝降级")
	}
	u.Channel = normalizeChannel(channel)
	if channel == ChannelCommit {
		u.ReleaseTag = ""
	}
	return u, nil
}
func resolveUpdate(gt, gh upstreamResult[Update]) (Update, error) {
	if gt.err != nil && gh.err != nil {
		return Update{}, errors.Join(gt.err, gh.err)
	}
	for _, err := range []error{gt.err, gh.err} {
		if err != nil && !errors.Is(err, errUpstreamUnavailable) && !errors.Is(err, context.DeadlineExceeded) {
			return Update{}, err
		}
	}
	if gt.err != nil || gt.value.TargetCommit == "" {
		if gh.err != nil {
			return Update{}, gh.err
		}
		return gh.value, nil
	}
	if gh.err != nil || gh.value.TargetCommit == "" {
		return gt.value, nil
	}
	if gt.value.ReleaseTag == gh.value.ReleaseTag {
		if gt.value.TargetCommit != gh.value.TargetCommit {
			return Update{}, errors.New("GitHub 和 Gitee 同名标签指向不同提交，已停止更新")
		}
		if gt.value.Delivery == SourceDelivery {
			return gh.value, nil
		}
	} else if compareVersion(gh.value.ReleaseTag, gt.value.ReleaseTag) > 0 {
		return gh.value, nil
	}
	return gt.value, nil
}

func (s GiteeSource) verifySource(ctx context.Context, tag, sha string) error {
	if !safeReleaseTag.MatchString(tag) || !commitPattern.MatchString(sha) {
		return errors.New("源码目标身份无效")
	}
	release, err := s.release(ctx, tag)
	if err != nil {
		return err
	}
	if *release.Prerelease || strings.Count(release.Body, "<!-- elysian-source/") != 1 || !strings.Contains(release.Body, "<!-- elysian-source/v1 "+sha+" -->") {
		return errors.New("源码发行版身份不一致，请重新检查更新")
	}
	actual, err := s.tagCommit(ctx, tag)
	if err != nil {
		return err
	}
	if actual != sha {
		return errors.New("Gitee 源码标签已变化，拒绝构建")
	}
	return nil
}

// 自动匹配仅用于检查。执行阶段必须使用已经确认的来源、正式标签与完整提交。
func (s automaticSource) Download(context.Context, string, string) error {
	return errors.New("下载前必须确定更新来源")
}
func downloadPinned(ctx context.Context, src Source, tag, sha, dst string) error {
	if tag == "" {
		return src.Download(ctx, sha, dst)
	}
	switch s := src.(type) {
	case GitHubSource:
		resp, err := s.get(ctx, s.api()+"/repos/"+panelRepository+"/releases/tags/"+url.PathEscape(tag))
		if err != nil {
			return err
		}
		defer resp.Body.Close()
		var rel githubRelease
		if json.NewDecoder(io.LimitReader(resp.Body, 2<<20)).Decode(&rel) != nil || !rel.formal() || rel.Tag != tag {
			return errors.New("GitHub 正式版身份不一致")
		}
		resolved, err := s.tagCommit(ctx, tag)
		if err != nil {
			return err
		}
		if resolved != sha {
			return errors.New("GitHub 标签提交已变化")
		}
		asset, err := s.releaseArtifact(ctx, rel, sha)
		if err != nil {
			return err
		}
		return downloadRelease(ctx, s.client(), "GitHub", asset, sha, dst)
	case GiteeSource:
		assets, index, err := s.ready(ctx, tag, sha)
		if err != nil {
			return err
		}
		item := index.Artifacts[runtime.GOARCH]
		asset, ok := assets[item.Name]
		if !ok {
			return fmt.Errorf("安装包不支持 %s", runtime.GOARCH)
		}
		asset.Digest = "sha256:" + item.SHA256
		return downloadRelease(ctx, s.client(), "Gitee", asset, sha, dst)
	default:
		return src.Download(ctx, sha, dst)
	}
}
