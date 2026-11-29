package cli

import (
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
)

// CLI 登录 Cookie 与后端地址原子保存到执行用户的 ~/.elysian/cli/session.json。
// ELYSIAN_PANEL_HOME 仅影响面板数据目录。

// cliStore 持有执行用户的 CLI 数据目录。
type cliStore struct{ dir string }

// StoredSession 本地凭据：后端地址与会话 Cookie（被顶／过期／登出时清除）。
type StoredSession struct {
	BaseURL string `json:"baseURL"`
	Cookie  string `json:"cookie"`
}

// newCLIStore 按用户主目录构造存储（dir 为空时按 $HOME/.elysian/cli 解析）。
func newCLIStore(dir string) (*cliStore, error) {
	if dir == "" {
		home, err := os.UserHomeDir()
		if err != nil {
			return nil, err
		}
		dir = filepath.Join(home, ".elysian", "cli")
	}
	return &cliStore{dir: dir}, nil
}

func (s *cliStore) sessionPath() string { return filepath.Join(s.dir, "session.json") }

// ReadSession 读取本地凭据；文件不存在返回零值（首次使用或已登出）。
func (s *cliStore) ReadSession() (StoredSession, error) {
	var stored StoredSession
	raw, err := readLocalFile(s.sessionPath())
	if err != nil || raw == nil {
		return stored, err
	}
	if err := json.Unmarshal(raw, &stored); err != nil {
		// 损坏文件按未登录处理，不阻断进入登录流程。
		return StoredSession{}, nil
	}
	return stored, nil
}

// WriteSession 原子保存凭据（目录 0700、文件 0600）。
func (s *cliStore) WriteSession(stored StoredSession) error {
	return writeLocalFile(s.sessionPath(), stored)
}

// ClearSession 清除本地凭据（被顶／过期／登出）。
func (s *cliStore) ClearSession() error {
	err := os.Remove(s.sessionPath())
	if err != nil && !errors.Is(err, fs.ErrNotExist) {
		return err
	}
	return nil
}

// readLocalFile 读取本地 JSON 文件；不存在返回 (nil, nil)。
func readLocalFile(path string) ([]byte, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		if errors.Is(err, fs.ErrNotExist) {
			return nil, nil
		}
		return nil, err
	}
	return raw, nil
}

// writeLocalFile 原子写（与 auth.fsx 同纪律的本地精简版）：目录 0700、临时文件
// 0600 + fsync + rename；payload 为 JSON 编码。
func writeLocalFile(path string, payload any) error {
	data, err := json.Marshal(payload)
	if err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return err
	}
	temporary, err := os.CreateTemp(filepath.Dir(path), filepath.Base(path)+".*.tmp")
	if err != nil {
		return err
	}
	defer os.Remove(temporary.Name())
	if _, err := temporary.Write(data); err != nil {
		temporary.Close()
		return err
	}
	if err := temporary.Chmod(0o600); err != nil {
		temporary.Close()
		return err
	}
	if err := temporary.Sync(); err != nil {
		temporary.Close()
		return err
	}
	if err := temporary.Close(); err != nil {
		return err
	}
	if err := os.Rename(temporary.Name(), path); err != nil {
		return err
	}
	dir, err := os.Open(filepath.Dir(path))
	if err != nil {
		return err
	}
	defer dir.Close()
	return dir.Sync()
}
