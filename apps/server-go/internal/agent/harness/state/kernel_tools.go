package state

import (
	"encoding/json"
	"slices"

	"elysian/server/internal/agent/tools"
)

// KernelKind identifies a Harness-owned handler independently of the persisted tool name.
type KernelKind string

const (
	KernelUserInput   KernelKind = "user-input"
	KernelPlan        KernelKind = "plan"
	KernelTaskHistory KernelKind = "task-history"
	KernelToolSearch  KernelKind = "tool-search"
)

type KernelDispatch uint8

const (
	DispatchAgent KernelDispatch = iota + 1
	DispatchCatalog
)

type KernelTool struct {
	Kind                   KernelKind
	Dispatch               KernelDispatch
	ContinuousOnly         bool
	CountsInLegacyRecovery bool
	Capability             Capability
}

const (
	UserInputSource     = "user-input"
	PlanSource          = "task-plan"
	TaskHistorySource   = "task-history"
	ToolDiscoverySource = "tool-discovery"
)

// The order is also the insertion order for new snapshots.
var kernelTools = [...]KernelTool{
	{Kind: KernelUserInput, Dispatch: DispatchAgent,
		Capability: Capability{Name: ToolUserInput, Source: UserInputSource, ReadOnly: true,
			Description: "缺少会影响结论或操作的目标、范围或偏好时，请用户选择后继续原任务。一次 1–3 题，每题 2–3 个单选项，用户也可自行填写。必须单独调用，不能与其他工具混批；已有明确默认值、可通过工具查询的信息和模型服务错误不应提问。用户回答不授予额外执行权限。",
			Parameters:  json.RawMessage(`{"type":"object","properties":{"questions":{"type":"array","minItems":1,"maxItems":3,"items":{"type":"object","properties":{"id":{"type":"string","minLength":1,"maxLength":64},"header":{"type":"string","minLength":1,"maxLength":40},"question":{"type":"string","minLength":1,"maxLength":1000},"recommendedOptionId":{"type":"string","maxLength":64},"options":{"type":"array","minItems":2,"maxItems":3,"items":{"type":"object","properties":{"id":{"type":"string","minLength":1,"maxLength":64},"label":{"type":"string","minLength":1,"maxLength":100},"description":{"type":"string","minLength":1,"maxLength":300}},"required":["id","label","description"],"additionalProperties":false}}},"required":["id","header","question","options"],"additionalProperties":false}}},"required":["questions"],"additionalProperties":false}`),
			Metadata:    tools.Metadata{Domain: "agent", Action: "request-user-input", Effect: "read", ReadOnly: true, Exposure: "agent", Version: "1"}},
	},
	{Kind: KernelPlan, Dispatch: DispatchAgent,
		Capability: Capability{Name: ToolPlan, Source: PlanSource, ReadOnly: true,
			Description: "规划并更新当前轮复杂任务的进度。提交完整的有序步骤列表，保留仍属同一步骤的稳定 ID；状态为 pending、in_progress 或 completed，最多一个进行中。问答、只读查询和单一交付目标的简单任务无需计划；只有 3 个及以上可独立检查的步骤、跨多个领域或要依据中间结果决策时才使用。根据新发现可增删或调整步骤，开始执行及确认完成时更新；只有结果已确认才标记完成，最终答复前核对。计划不授予执行权限。",
			Parameters:  json.RawMessage(`{"type":"object","properties":{"steps":{"type":"array","minItems":1,"maxItems":20,"items":{"type":"object","properties":{"id":{"type":"string","minLength":1,"maxLength":64},"title":{"type":"string","minLength":1,"maxLength":200},"status":{"type":"string","enum":["pending","in_progress","completed"]}},"required":["id","title","status"],"additionalProperties":false}}},"required":["steps"],"additionalProperties":false}`),
			Metadata:    tools.Metadata{Domain: "agent", Action: "update-plan", Effect: "read", ReadOnly: true, Exposure: "agent", Version: "1"}},
	},
	{Kind: KernelTaskHistory, Dispatch: DispatchAgent, ContinuousOnly: true, CountsInLegacyRecovery: true,
		Capability: Capability{Name: ToolTaskHistory, Source: TaskHistorySource, ReadOnly: true,
			Description: "只读检索当前任务的持久事件、工具回执和模型回复。支持证据引用 runId:eventSeq、关键词和增量游标；每次最多20项、16KiB。长记录按原引用与 nextOffset 分段读取。用于压缩后追溯原始事实，不能读取其他任务，不授予执行权限。",
			Parameters:  json.RawMessage(`{"type":"object","properties":{"reference":{"type":"string","maxLength":200},"keyword":{"type":"string","maxLength":200},"cursor":{"type":"string","maxLength":32},"offset":{"type":"integer","minimum":0}},"additionalProperties":false}`),
			Metadata:    tools.Metadata{Domain: "agent", Action: "task-history", Effect: "read", ReadOnly: true, Exposure: "agent", Version: "1"}},
	},
	{Kind: KernelToolSearch, Dispatch: DispatchCatalog,
		Capability: Capability{
			Name: ToolSearch, Source: ToolDiscoverySource, ReadOnly: true,
			Description: "按任务关键词、领域或精确工具名搜索并加载已授权工具。支持中文和英文，如容器列表、数据库、文件、日志、网站、技能、MCP、Bash。每次最多 5 项，匹配工具从下一次模型请求起可调用；搜索不执行实际操作。同一子目标最多连续搜索两次；无匹配或结果不适用时按目录摘要的 notes 能力边界判断，不要反复换词，用 nextOffset 继续分页。",
			Parameters:  json.RawMessage(`{"type":"object","properties":{"query":{"type":"string","minLength":1,"maxLength":256},"limit":{"type":"integer","minimum":1,"maximum":5},"offset":{"type":"integer","minimum":0,"maximum":512}},"required":["query"],"additionalProperties":false}`),
			Metadata:    tools.Metadata{Domain: "tools", Action: "search", Effect: "read", Exposure: "agent", Backend: "store", Version: "1", ReadOnly: true},
		},
	},
}

func (k KernelTool) clone() KernelTool {
	k.Capability.Parameters = slices.Clone(k.Capability.Parameters)
	return k
}

func KernelTools() []KernelTool {
	result := make([]KernelTool, len(kernelTools))
	for i, tool := range kernelTools {
		result[i] = tool.clone()
	}
	return result
}

func KernelToolByName(name string) (KernelTool, bool) {
	for _, tool := range kernelTools {
		if tool.Capability.Name == name {
			return tool.clone(), true
		}
	}
	return KernelTool{}, false
}

func IsKernelTool(name string) bool {
	for _, tool := range kernelTools {
		if tool.Capability.Name == name {
			return true
		}
	}
	return false
}

func IsKernelSource(source string) bool {
	for _, tool := range kernelTools {
		if tool.Capability.Source == source {
			return true
		}
	}
	return false
}

// CountsInLegacyRecovery preserves which historical call records count as progress.
func CountsInLegacyRecovery(name string) bool {
	for _, tool := range kernelTools {
		if tool.Capability.Name == name {
			return tool.CountsInLegacyRecovery
		}
	}
	return true
}
