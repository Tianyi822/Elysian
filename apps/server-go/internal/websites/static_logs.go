package websites

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"syscall"
	"time"

	"elysian/server/internal/middleware"
	"elysian/server/internal/shared"
	"github.com/go-chi/chi/v5"
)

type accessEntry struct {
	Path       string  `json:"path"`
	Status     int     `json:"status"`
	DurationMS float64 `json:"durationMs"`
}
type accessPage struct {
	Entries []accessEntry `json:"entries"`
	Next    string        `json:"next,omitempty"`
}

func ensureLogDir(id string) error {
	if !safeDeploymentID(id) {
		return errors.New("站点 ID 无效")
	}
	for _, dir := range []string{accessRoot, filepath.Join(accessRoot, id)} {
		if err := os.Mkdir(dir, 0750); err != nil && !os.IsExist(err) {
			return err
		}
		real, err := filepath.EvalSymlinks(dir)
		if err != nil || real != dir {
			return errors.New("日志目录不可信")
		}
		if dir != accessRoot {
			// 以宿主服务持有的专属日志根为准，面板不需要在容器内解析宿主账号。
			root, err := os.Stat(accessRoot)
			if err != nil {
				return err
			}
			stat := root.Sys().(*syscall.Stat_t)
			if !root.IsDir() || stat.Uid != uint32(os.Geteuid()) || root.Mode().Perm()&0022 != 0 {
				return errors.New("日志根目录权限不可信")
			}
			info, err := os.Lstat(dir)
			if err != nil || !info.IsDir() {
				return errors.New("站点日志目录不可信")
			}
			owner := info.Sys().(*syscall.Stat_t)
			if owner.Uid != stat.Uid {
				return errors.New("站点日志目录属主不可信")
			}
			if owner.Gid != stat.Gid {
				if err = os.Chown(dir, -1, int(stat.Gid)); err != nil {
					return err
				}
			}
			if info.Mode().Perm() != 0770 {
				if err = os.Chmod(dir, 0770); err != nil {
					return err
				}
			}
		}
	}
	return nil
}

func (s *websiteService) event(id, message string) {
	if s.deployments == nil || !safeDeploymentID(id) {
		return
	}
	path := filepath.Join(s.deployments.logRoot, "site-"+id+".log")
	if info, err := os.Stat(path); err == nil && info.Size() > 1<<20 {
		_ = os.Rename(path, path+".1")
	}
	f, err := os.OpenFile(path, os.O_CREATE|os.O_APPEND|os.O_WRONLY|syscall.O_NOFOLLOW, 0600)
	if err == nil {
		defer f.Close()
		fmt.Fprintln(f, time.Now().UTC().Format(time.RFC3339), message)
	}
}

func (s *websiteService) staticEvents(id string) ([]string, error) {
	if !safeDeploymentID(id) || s.deployments == nil {
		return []string{}, nil
	}
	data, err := os.ReadFile(filepath.Join(s.deployments.logRoot, "site-"+id+".log"))
	if os.IsNotExist(err) {
		return []string{}, nil
	}
	if err != nil {
		return nil, err
	}
	lines := strings.Split(strings.TrimSpace(string(data)), "\n")
	return lines[max(0, len(lines)-200):], nil
}

// 游标绑定已核对的日志 inode 和字节位置。轮转发生后仍从同一文件继续。
func (s *websiteService) accessLogs(ctx context.Context, id, cursor string) (accessPage, error) {
	page := accessPage{Entries: []accessEntry{}}
	row, err := s.record(ctx, id)
	if err != nil {
		return page, err
	}
	if !staticSite(row) || !safeDeploymentID(id) {
		return page, shared.InvalidRequest("仅静态站点提供访问日志")
	}
	return readAccessPage(ctx, filepath.Join(accessRoot, id), cursor)
}

func readAccessPage(ctx context.Context, dir, cursor string) (accessPage, error) {
	page := accessPage{Entries: []accessEntry{}}
	real, err := filepath.EvalSymlinks(dir)
	if os.IsNotExist(err) {
		return page, nil
	}
	if err != nil || dir != real {
		return page, errors.New("访问日志目录不可信")
	}
	files, err := os.ReadDir(dir)
	if err != nil {
		return page, err
	}
	sort.Slice(files, func(i, j int) bool { return files[i].Name() > files[j].Name() })
	var inode uint64
	var pos int64
	if cursor != "" {
		if _, err = fmt.Sscanf(cursor, "%d-%d", &inode, &pos); err != nil || pos < 0 || inode == 0 || fmt.Sprintf("%d-%d", inode, pos) != cursor {
			return page, shared.InvalidRequest("日志游标无效")
		}
	}
	for _, entry := range files {
		name := entry.Name()
		if !entry.Type().IsRegular() || !(name == "access.log" || strings.HasPrefix(name, "access-") && strings.HasSuffix(name, ".log")) {
			continue
		}
		info, e := entry.Info()
		if e != nil {
			return page, e
		}
		if time.Since(info.ModTime()) > 30*24*time.Hour {
			continue
		}
		ino := info.Sys().(*syscall.Stat_t).Ino
		end := info.Size()
		if cursor != "" {
			if ino != inode {
				continue
			}
			cursor = ""
			end = min(end, pos)
		}
		if end == 0 {
			continue
		}
		if len(page.Entries) >= 200 {
			page.Next = fmt.Sprintf("%d-%d", ino, end)
			break
		}
		f, e := os.OpenFile(filepath.Join(dir, name), os.O_RDONLY|syscall.O_NOFOLLOW, 0)
		if e != nil {
			return page, e
		}
		e = readAccessTail(ctx, f, ino, end, &page)
		f.Close()
		if e != nil || page.Next != "" {
			return page, e
		}
	}
	if cursor != "" {
		return page, shared.InvalidRequest("日志已轮转过期，请刷新")
	}
	return page, nil
}

func readAccessTail(ctx context.Context, f *os.File, ino uint64, end int64, page *accessPage) error {
	info, err := f.Stat()
	if err != nil || !info.Mode().IsRegular() || info.Sys().(*syscall.Stat_t).Ino != ino || info.Sys().(*syscall.Stat_t).Nlink != 1 {
		return errors.New("日志文件已变化")
	}
	for end > 0 {
		if err = ctx.Err(); err != nil {
			return err
		}
		start := max(0, end-(256<<10))
		r := bufio.NewReader(io.NewSectionReader(f, start, end-start))
		if start > 0 {
			skip, _ := r.ReadString('\n')
			start += int64(len(skip))
		}
		if start == end {
			return errors.New("访问日志单行过长")
		}
		var entries []accessEntry
		var offsets []int64
		offset := start
		for offset < end {
			line, err := r.ReadBytes('\n')
			if err != nil {
				if err == io.EOF {
					break
				}
				return err
			}
			var record struct {
				Path     string
				Status   int
				Duration float64
			}
			if json.Unmarshal(line, &record) == nil && strings.HasPrefix(record.Path, "/") && record.Status >= 100 && record.Status <= 599 {
				path, _, _ := strings.Cut(record.Path, "?")
				entries = append(entries, accessEntry{path, record.Status, record.Duration * 1000})
				offsets = append(offsets, offset)
			}
			offset += int64(len(line))
		}
		for i := len(entries) - 1; i >= 0; i-- {
			if len(page.Entries) == 200 {
				page.Next = strconv.FormatUint(ino, 10) + "-" + strconv.FormatInt(offsets[i+1], 10)
				return nil
			}
			page.Entries = append(page.Entries, entries[i])
		}
		end = start
		if len(page.Entries) == 200 && end > 0 {
			page.Next = fmt.Sprintf("%d-%d", ino, end)
			return nil
		}
	}
	return nil
}
func (s *websiteService) serveAccessLogs(w http.ResponseWriter, r *http.Request) {
	page, err := s.accessLogs(r.Context(), chi.URLParam(r, "id"), r.URL.Query().Get("cursor"))
	if err != nil {
		middleware.WriteError(w, err)
		return
	}
	w.Header().Set("Cache-Control", "no-store")
	shared.SendJSON(w, 200, page)
}

func removeSiteLogs(id string) error {
	if !safeDeploymentID(id) {
		return errors.New("站点 ID 无效")
	}
	real, err := filepath.EvalSymlinks(accessRoot)
	if os.IsNotExist(err) {
		return nil
	}
	if err != nil || real != accessRoot {
		return errors.New("访问日志目录不可信")
	}
	return os.RemoveAll(filepath.Join(accessRoot, id))
}
