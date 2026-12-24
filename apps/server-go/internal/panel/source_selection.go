package panel

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/url"
	"regexp"
	"runtime"
	"strconv"
	"strings"

	"elysian/server/internal/shared"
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

func (m Manager) selectSource(choice UpdateSource) (Source, error) {
	choice = normalizeSource(choice)
	if !validSource(choice) {
		return nil, shared.InvalidRequest("更新来源无效，请选择 GitHub 或 Gitee")
	}
	if s := m.Sources[choice]; s != nil {
		return s, nil
	}
	// Gitee 是独立仓库。没有注入桩或专用客户端时也必须直接访问 Gitee，
	// 不能沿用 GitHub Source，否则界面选择 Gitee 仍会请求 GitHub。
	if choice == SourceGitee {
		return GiteeSource{}, nil
	}
	if m.Source != nil {
		return m.Source, nil
	}
	return DefaultSource(), nil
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
