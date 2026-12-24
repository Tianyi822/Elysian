package panel

import (
	"strings"
	"testing"
)

func automaticUpdate(source UpdateSource, tag, sha, delivery string) Update {
	return Update{
		Repository: panelRepository, Source: source, Channel: ChannelRelease,
		ReleaseTag: tag, TargetCommit: sha, Delivery: delivery, Available: true,
	}
}

func TestResolveUpdatePrefersGiteePrecompiledWhenBothSitesMatch(t *testing.T) {
	sha := strings.Repeat("a", 40)
	got, err := resolveUpdate(upstreamResult[Update]{value: automaticUpdate(SourceGitee, "v1.2.0", sha, PrecompiledDelivery)}, upstreamResult[Update]{value: automaticUpdate(SourceGitHub, "v1.2.0", sha, PrecompiledDelivery)})
	if err != nil || got.Source != SourceGitee || got.Delivery != PrecompiledDelivery {
		t.Fatalf("expected Gitee package, got %+v, %v", got, err)
	}
}

func TestResolveUpdateFallsBackToGitHubPackageForGiteeSourceRelease(t *testing.T) {
	sha := strings.Repeat("b", 40)
	got, err := resolveUpdate(upstreamResult[Update]{value: automaticUpdate(SourceGitee, "v1.3.0", sha, SourceDelivery)}, upstreamResult[Update]{value: automaticUpdate(SourceGitHub, "v1.3.0", sha, PrecompiledDelivery)})
	if err != nil || got.Source != SourceGitHub || got.Delivery != PrecompiledDelivery {
		t.Fatalf("expected GitHub package fallback, got %+v, %v", got, err)
	}
}

func TestResolveUpdateKeepsNewerGiteeSourceBuildWhenGitHubIsOlder(t *testing.T) {
	sha := strings.Repeat("c", 40)
	got, err := resolveUpdate(upstreamResult[Update]{value: automaticUpdate(SourceGitee, "v1.4.0", sha, SourceDelivery)}, upstreamResult[Update]{value: automaticUpdate(SourceGitHub, "v1.3.0", sha, PrecompiledDelivery)})
	if err != nil || got.Source != SourceGitee || got.Delivery != SourceDelivery {
		t.Fatalf("expected newer Gitee source release, got %+v, %v", got, err)
	}
}

func TestResolveUpdateRejectsDifferentCommitsForSameTag(t *testing.T) {
	got, err := resolveUpdate(upstreamResult[Update]{value: automaticUpdate(SourceGitee, "v1.2.0", strings.Repeat("a", 40), PrecompiledDelivery)}, upstreamResult[Update]{value: automaticUpdate(SourceGitHub, "v1.2.0", strings.Repeat("b", 40), PrecompiledDelivery)})
	if err == nil || !strings.Contains(err.Error(), "不同提交") || got.TargetCommit != "" {
		t.Fatalf("same tag with different commits was accepted: %+v, %v", got, err)
	}
}

func TestResolveUpdateUsesAvailableSiteWhenOtherSiteIsUnavailable(t *testing.T) {
	sha := strings.Repeat("d", 40)
	got, err := resolveUpdate(upstreamResult[Update]{err: errUpstreamUnavailable}, upstreamResult[Update]{value: automaticUpdate(SourceGitHub, "v1.2.0", sha, PrecompiledDelivery)})
	if err != nil || got.Source != SourceGitHub || got.TargetCommit != sha {
		t.Fatalf("available site was not selected: %+v, %v", got, err)
	}
}
