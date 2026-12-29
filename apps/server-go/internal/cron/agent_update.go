package cron

import (
	"bytes"
	"context"
	"encoding/json/jsontext"
	jsonv2 "encoding/json/v2"
	"io"
	"strings"

	"elysian/server/internal/contract"
	"elysian/server/internal/shared"
)

// AgentUpdate 仅用于 Ely。缺省字段保留原值，显式提交的载荷整体替换。
type AgentUpdate struct {
	ID                string                `json:"id"`
	ExpectedUpdatedAt string                `json:"expectedUpdatedAt"`
	Name              *string               `json:"name"`
	Description       *string               `json:"description"`
	Enabled           *bool                 `json:"enabled"`
	Schedule          *string               `json:"schedule"`
	Payload           *contract.CronPayload `json:"payload"`
	RunAs             *string               `json:"runAs"`
	WorkingDir        *string               `json:"workingDir"`
	TimeoutSeconds    *int                  `json:"timeoutSeconds"`
	OverlapPolicy     *string               `json:"overlapPolicy"`
	Env               []struct {
		Key    string  `json:"key"`
		Value  *string `json:"value"`
		Action *string `json:"action"`
	} `json:"env"`
}

// DecodeAgentUpdate 在审批和派发时使用相同的区分大小写、拒绝重复键的解码器。
func DecodeAgentUpdate(raw []byte) (AgentUpdate, error) {
	var patch AgentUpdate
	invalid := shared.InvalidRequest("定时任务更新参数无效")
	if err := jsonv2.Unmarshal(raw, &patch, jsonv2.RejectUnknownMembers(true)); err != nil {
		return AgentUpdate{}, invalid
	}
	dec := jsontext.NewDecoder(bytes.NewReader(raw))
	for {
		token, err := dec.ReadToken()
		if err == io.EOF {
			break
		}
		if err != nil || token.Kind() == 'n' {
			return AgentUpdate{}, invalid
		}
	}
	id, err := requireJobID(patch.ID)
	if err != nil {
		return AgentUpdate{}, err
	}
	patch.ID = id
	for _, v := range []*string{patch.Name, patch.Schedule, patch.RunAs, patch.OverlapPolicy} {
		if v != nil && strings.TrimSpace(*v) == "" {
			return AgentUpdate{}, shared.InvalidRequest("任务名称、规则、账号和防重叠策略不能设为空")
		}
	}
	for _, v := range patch.Env {
		if (v.Action == nil) == (v.Value == nil) || (v.Action != nil && *v.Action != "remove") {
			return AgentUpdate{}, shared.InvalidRequest("普通环境变量须指定 value 或单独使用 remove 删除")
		}
	}
	return patch, nil
}

func (s *service) validateAgentUpdate(ctx context.Context, before StoredJob, patch AgentUpdate) (ValidatedJob, []contract.CronPlanDiff, error) {
	input := JobMutationInput{
		ForAgent:       true,
		Name:           before.Name,
		Description:    before.Description,
		Enabled:        patch.Enabled,
		Schedule:       before.Schedule,
		Payload:        before.Payload,
		RunAs:          before.RunAs,
		WorkingDir:     before.WorkingDir,
		TimeoutSeconds: &before.TimeoutSeconds,
		OverlapPolicy:  before.OverlapPolicy,
	}
	if patch.Name != nil {
		input.Name = *patch.Name
	}
	if patch.Description != nil {
		input.Description = *patch.Description
	}
	if patch.Schedule != nil {
		input.Schedule = *patch.Schedule
	}
	if patch.Payload != nil {
		input.Payload = *patch.Payload
	}
	if patch.RunAs != nil {
		input.RunAs = *patch.RunAs
	}
	if patch.WorkingDir != nil {
		input.WorkingDir = *patch.WorkingDir
	}
	if patch.TimeoutSeconds != nil {
		input.TimeoutSeconds = patch.TimeoutSeconds
	}
	if patch.OverlapPolicy != nil {
		input.OverlapPolicy = *patch.OverlapPolicy
	}

	// 保留所有补丁条目，让 validateEnv 统一检查重复、受保护键和敏感键。
	touched := make(map[string]bool, len(patch.Env))
	for _, v := range patch.Env {
		touched[v.Key] = true
		item := contract.CronEnvInput{Key: v.Key}
		if v.Value != nil {
			item.Value = *v.Value
		} else {
			item.Action = "remove"
		}
		input.Env = append(input.Env, item)
	}
	for _, v := range before.Env {
		if !v.Secret && !touched[v.Key] {
			input.Env = append(input.Env, contract.CronEnvInput{Key: v.Key, Value: v.Value})
		}
	}
	after, err := ValidateJobInput(ctx, input, &before, s.accounts, s.lookupBin)
	if err != nil {
		return ValidatedJob{}, nil, err
	}
	diffs := diffCronJobs(before, after)
	if len(diffs) == 0 {
		return ValidatedJob{}, nil, shared.InvalidRequest("请至少修改一项任务配置")
	}
	return after, diffs, nil
}
