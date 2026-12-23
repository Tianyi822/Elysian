package panel

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"sort"

	"elysian/server/internal/config"
)

const releaseCacheLimit = 30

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
		if row.Tag == "" || len(row.Tag) > 1024 || seen[row.Tag] {
			return nil
		}
		seen[row.Tag] = true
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
		if _, exists := byTag[row.Tag]; !exists {
			byTag[row.Tag] = row
		}
	}
	rows := make([]ReleaseLog, 0, len(byTag))
	for _, row := range byTag {
		rows = append(rows, row)
	}
	sort.SliceStable(rows, func(i, j int) bool {
		if !rows[i].Time.Equal(rows[j].Time) {
			return rows[i].Time.After(rows[j].Time)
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
		if a[i] != b[i] {
			return false
		}
	}
	return true
}

// ReleasesFrom 返回正式发版记录。已有版本沿用本地缓存，新版本从上游补充，缓存最多保留 30 条。
func (m Manager) ReleasesFrom(ctx context.Context, source UpdateSource, limit int) ([]ReleaseLog, error) {
	source = normalizeSource(source)
	selected, err := selectSource(m.Source, source, m.Sources)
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
