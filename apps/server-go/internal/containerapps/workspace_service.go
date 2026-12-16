package containerapps

import (
	"context"
	"errors"

	"elysian/server/internal/shared"
)

type workspaceService struct {
	registry *Registry
	builds   *BuildManager
}

// resolvePath 先解析工作区目录，再校验工作区内的相对路径。
func (s workspaceService) resolvePath(slug, path string) (string, string, error) {
	if err := ValidateSlug(slug); err != nil {
		return "", "", badRequest(err)
	}
	dir, err := s.registry.Directory(slug)
	if err != nil {
		return "", "", err
	}
	rel, err := NormalizeRelative(path)
	if err != nil {
		return "", "", badRequest(err)
	}
	return dir, rel, nil
}

func (s workspaceService) lockEditable(ctx context.Context, slug string) (func(), error) {
	release, err := s.registry.LockWorkspace(ctx, slug)
	if err != nil {
		return nil, err
	}
	if s.builds != nil && s.builds.HasActive(slug) {
		release()
		return nil, shared.Conflict("工作区有进行中的构建任务，请先取消或等待完成")
	}
	return release, nil
}

// removeLocked 由持有 lockEditable 工作区锁的调用方执行。
func (s workspaceService) removeLocked(slug string) error {
	if err := s.registry.Delete(slug); err != nil {
		return err
	}
	// 删除成功后清理残留任务。
	if s.builds != nil {
		s.builds.InterruptActive(slug, workspaceDeletedMessage)
	}
	return nil
}

func checkDigest(dir, expected string) error {
	if expected == "" {
		return nil
	}
	digest, err := WorkspaceDigest(dir)
	if err != nil {
		return err
	}
	if digest != expected {
		return shared.Conflict("工作区内容已变化，请重新读取并审批")
	}
	return nil
}
func (s workspaceService) remove(ctx context.Context, slug, expected string) error {
	release, err := s.lockEditable(ctx, slug)
	if err != nil {
		return err
	}
	defer release()
	if expected != "" {
		dir, err := s.registry.Directory(slug)
		if err != nil {
			return err
		}
		if err := checkDigest(dir, expected); err != nil {
			return err
		}
	}
	return s.removeLocked(slug)
}
func (s workspaceService) edit(ctx context.Context, slug, path, content, expected string, remove bool) (any, error) {
	release, err := s.lockEditable(ctx, slug)
	if err != nil {
		return nil, err
	}
	defer release()
	dir, rel, err := s.resolvePath(slug, path)
	if err != nil {
		return nil, err
	}
	if err := checkDigest(dir, expected); err != nil {
		return nil, err
	}
	if remove {
		if err := DeleteFile(dir, rel); err != nil {
			return nil, err
		}
		return map[string]bool{"removed": true}, nil
	}
	return WriteContent(dir, rel, content)
}
func (s workspaceService) read(slug, path string) (contentBody, error) {
	dir, rel, err := s.resolvePath(slug, path)
	if err != nil {
		return contentBody{}, err
	}
	content, entry, err := ReadContent(dir, rel)
	return contentBody{Path: entry.Path, Content: content, File: entry}, err
}

func (s workspaceService) checkCompose(slug, path string) (CheckResult, error) {
	dir, rel, err := s.resolvePath(slug, path)
	if err != nil {
		return CheckResult{}, err
	}
	content, _, err := ReadContent(dir, rel)
	if err != nil {
		return CheckResult{}, err
	}
	result, err := CheckCompose(dir, rel, content)
	if err != nil {
		return CheckResult{}, badRequest(err)
	}
	return result, nil
}

// badRequest 把输入校验类错误统一成 400，避免用户写错路径却收到 500；带状态码的
// 错误（文件不存在等）原样透传，由 writeError 映射。
func badRequest(err error) error {
	if err == nil {
		return nil
	}
	var invalid *shared.InvalidRequestError
	var fileNotFound *FileNotFoundError
	if errors.As(err, &invalid) || errors.As(err, &fileNotFound) {
		return err
	}
	return shared.InvalidRequest(err.Error())
}
