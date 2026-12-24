package panel

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"sort"
	"time"

	"elysian/server/internal/config"
)

const (
	releaseDisplayLimit = 30
	releaseCacheLimit   = 100
)

type releaseCache struct {
	Version  int          `json:"version"`
	Source   UpdateSource `json:"source"`
	Releases []ReleaseLog `json:"releases"`
}

func releaseLimit(limit int) int {
	if limit < 1 || limit > releaseCacheLimit {
		return releaseCacheLimit
	}
	return limit
}

func normalizedReleaseTime(value *time.Time) *time.Time {
	if value == nil || value.IsZero() {
		return nil
	}
	utc := value.UTC()
	return &utc
}

func (s Store) readReleaseCache(source UpdateSource) []ReleaseLog {
	b, err := os.ReadFile(s.releaseCachePath(source))
	if err != nil {
		return nil
	}
	var cache releaseCache
	if json.Unmarshal(b, &cache) != nil || cache.Version != 1 || normalizeSource(cache.Source) != normalizeSource(source) {
		return nil
	}
	seen := make(map[string]bool, len(cache.Releases))
	for _, row := range cache.Releases {
		if row.Tag == "" || len(row.Tag) > 1024 || seen[row.Tag] || (row.Source != "" && row.Source != normalizeSource(source)) {
			return nil
		}
		seen[row.Tag] = true
	}
	for i := range cache.Releases {
		cache.Releases[i].Time = normalizedReleaseTime(cache.Releases[i].Time)
	}
	return cache.Releases
}

func (s Store) writeReleaseCache(source UpdateSource, releases []ReleaseLog) {
	path := s.releaseCachePath(source)
	if err := os.MkdirAll(filepath.Dir(path), 0700); err != nil {
		return
	}
	_ = config.AtomicJSON(path, releaseCache{Version: 1, Source: normalizeSource(source), Releases: releases})
}

func mergeReleases(cached, upstream []ReleaseLog, limit int) []ReleaseLog {
	byTag := make(map[string]ReleaseLog, len(cached)+len(upstream))
	for _, row := range cached {
		if row.Tag != "" {
			byTag[row.Tag] = row
		}
	}
	for _, row := range upstream {
		if row.Tag == "" {
			continue
		}
		// 两站都会在同一正式版补传安装包并更新正文。
		byTag[row.Tag] = row
	}
	rows := make([]ReleaseLog, 0, len(byTag))
	for _, row := range byTag {
		rows = append(rows, row)
	}
	sort.SliceStable(rows, func(i, j int) bool {
		left, right := normalizedReleaseTime(rows[i].Time), normalizedReleaseTime(rows[j].Time)
		if left == nil || right == nil {
			if left != nil {
				return true
			}
			if right != nil {
				return false
			}
		} else if !left.Equal(*right) {
			return left.After(*right)
		}
		return rows[i].Tag > rows[j].Tag
	})
	if len(rows) > limit {
		rows = rows[:limit]
	}
	return rows
}

func sameReleases(a, b []ReleaseLog) bool {
	if len(a) != len(b) {
		return false
	}
	for i := range a {
		if a[i].Tag != b[i].Tag || a[i].Notes != b[i].Notes {
			return false
		}
		left, right := normalizedReleaseTime(a[i].Time), normalizedReleaseTime(b[i].Time)
		if left == nil || right == nil {
			if left != nil || right != nil {
				return false
			}
		} else if !left.Equal(*right) {
			return false
		}
	}
	return true
}

func (m Manager) Releases(ctx context.Context, limit int) ([]ReleaseLog, error) {
	return m.ReleasesFrom(ctx, requestSource(ctx), limit)
}

// ReleasesFrom 按标签刷新正式发版记录，保留本次未返回的历史缓存，最多 100 条。
func (m Manager) ReleasesFrom(ctx context.Context, source UpdateSource, limit int) ([]ReleaseLog, error) {
	source = normalizeSource(source)
	selected, err := m.selectSource(source)
	if err != nil {
		return nil, err
	}
	limit = releaseLimit(limit)
	cached := m.Store.readReleaseCache(source)
	upstream, fetchErr := selected.Releases(ctx, releaseCacheLimit)
	if fetchErr != nil {
		if len(cached) > 0 {
			return cached[:min(limit, len(cached))], nil
		}
		return nil, fetchErr
	}
	merged := mergeReleases(cached, upstream, releaseCacheLimit)
	if !sameReleases(cached, merged) {
		m.Store.writeReleaseCache(source, merged)
	}
	if len(merged) > limit {
		merged = merged[:limit]
	}
	return merged, nil
}
