package security

// seam.SystemAccounts 实现（files 域消费的 getent 通道）：等价 `getent passwd`，
// NSS 源（勿改读 /etc/passwd）；`getent passwd <name>` 退出码 2（查无结果）归一为
// (nil, nil)。

import (
	"context"
	"errors"
	"strconv"
	"strings"

	"elysian/server/internal/seam"
)

// systemAccounts getent passwd 通道；exec 注入命令执行（ctx 取消即中止）。
type systemAccounts struct {
	exec func(ctx context.Context, name string, args []string) (string, string, error)
}

// NewSystemAccounts 产出 files 域消费的 getent 通道。
func NewSystemAccounts() seam.SystemAccounts {
	return &systemAccounts{exec: execContextOutput}
}

// PasswdAll 等价 `getent passwd`（NSS 源）；仅执行失败返回 error。
func (s *systemAccounts) PasswdAll(ctx context.Context) ([]seam.PasswdRecord, error) {
	output, err := s.getent(ctx, "passwd")
	if err != nil {
		return nil, err
	}
	records := ParseGetentPasswd(output)
	if records == nil {
		records = []seam.PasswdRecord{}
	}
	return records, nil
}

// PasswdByName 等价 `getent passwd <name>`；退出码 2（查无结果）归一为 (nil, nil)。
func (s *systemAccounts) PasswdByName(ctx context.Context, name string) (*seam.PasswdRecord, error) {
	output, err := s.getent(ctx, "passwd", name)
	if err != nil {
		return nil, err
	}
	records := ParseGetentPasswd(output)
	if len(records) == 0 {
		return nil, nil
	}
	return &records[0], nil
}

// getent 经注入的执行函数跑一次 getent（退出码语义归一在 runGetentViaExecFile）。
func (s *systemAccounts) getent(ctx context.Context, args ...string) (string, error) {
	exec := s.exec
	if exec == nil {
		exec = execContextOutput
	}
	return runGetentViaExecFile(func(name string, argv []string) (string, string, error) {
		return exec(ctx, name, argv)
	}, args)
}

// SystemGroupIDs 通过宿主 NSS 查询主组和补充组。id 对账号不存在返回失败，
// 避免 getent initgroups 将查无账号与没有补充组都返回空列表。
func SystemGroupIDs(ctx context.Context, name string) ([]uint32, error) {
	output, _, err := execContextOutput(ctx, "id", []string{"-G", "--", name})
	if err != nil {
		return nil, errors.New("查询宿主账号组失败")
	}
	return parseGroupIDs(output)
}

func parseGroupIDs(output string) ([]uint32, error) {
	fields := strings.Fields(output)
	if len(fields) == 0 {
		return nil, errors.New("宿主账号组为空")
	}
	groups := make([]uint32, 0, len(fields))
	for _, field := range fields {
		gid, err := strconv.ParseUint(field, 10, 32)
		if err != nil || gid == 1<<32-1 {
			return nil, errors.New("宿主账号组标识无效")
		}
		groups = append(groups, uint32(gid))
	}
	return groups, nil
}
