package harness

import (
	"context"
	"crypto/sha256"
	"elysian/server/internal/agent/hostexec"
	"encoding/hex"
	"encoding/json"
	"errors"
	"strings"
	"time"
	"unicode/utf8"

	"elysian/server/internal/agent/execution"
	execconfig "elysian/server/internal/agent/execution/config"
	"elysian/server/internal/agent/harness/skills"
	"elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/harness/workspace"
	"elysian/server/internal/agent/jsonvalue"
	"elysian/server/internal/agent/mcp"
	"elysian/server/internal/agent/tools"
	"elysian/server/internal/contract"
	"elysian/server/internal/shared"
)

// Extensions 的资源由装配层构造并注入；Worker 永远不接触这些对象。
type Extensions struct {
	PrepareCronPlan func(ctx context.Context, toolName string, rawArgs []byte) (*contract.CronPlan, error)
	MountRoot       string
	InspectFileRoot func(context.Context, string, bool) (FileRootIdentity, error)
	BuiltinSchemas  func() []tools.PublicSchema
	Skills          *skills.Store
	Servers         *mcp.Store
	MCP             *mcp.Client
	Config          *execconfig.Store
	Executor        *execution.Executor
	Workspaces      *workspace.Store
	// 仅保存可公开的装配诊断，不包含配置正文或凭据。
	SkillsReason    string
	MCPReason       string
	ExecutionReason string
}

var _ AgentCatalog = (*Extensions)(nil)

func (e *Extensions) ExtensionServices() *ExtensionServices {
	return &ExtensionServices{
		Skills: e.Skills, Servers: e.Servers, MCP: e.MCP, Config: e.Config,
		Executor: e.Executor, Workspaces: e.Workspaces,
		SkillsReason: e.SkillsReason, MCPReason: e.MCPReason, ExecutionReason: e.ExecutionReason,
	}
}

func (e *Extensions) ExtensionStatus() (skills, mcp, execution RuntimeCapability) {
	skills = extensionAvailability(e.Skills != nil, e.SkillsReason, "技能存储未就绪")
	mcp = extensionAvailability(e.Servers != nil && e.MCP != nil, e.MCPReason, "MCP 服务尚未就绪")
	execution = extensionAvailability(e.Config != nil && e.Executor != nil && e.Workspaces != nil, e.ExecutionReason, "容器执行能力尚未就绪")
	return
}

func capabilityAlias(prefix, id, name string) string {
	s := sha256.Sum256([]byte(id + "\x00" + name))
	return prefix + "_" + hex.EncodeToString(s[:12])
}

var contains = state.Contains

func emptyParameters() json.RawMessage {
	return json.RawMessage(`{"type":"object","properties":{},"additionalProperties":false}`)
}

func (e *Extensions) SnapshotForAgent(ctx context.Context, env Environment, modern bool) (CapabilitySnapshot, error) {
	s := CapabilitySnapshot{Environment: env, Tools: []Capability{}}
	if runtimeAccessEnabled(ctx) {
		s.AuthorizationMode = AuthorizationOnDemand
	}
	s.Environment.Skills = append([]RevisionRef(nil), env.Skills...)
	s.Environment.Servers = append([]RevisionRef(nil), env.Servers...)
	builtinNames := map[string]bool{}
	if e.BuiltinSchemas != nil {
		for _, schema := range e.BuiltinSchemas() {
			if schema.Metadata.Exposure == "agent" {
				builtinNames[schema.Name] = true
			}
		}
	}
	if len(env.Skills) > 0 && e.SkillsReason != "" {
		return s, bad("skill-unavailable", e.SkillsReason)
	}
	if len(env.Servers) > 0 && e.MCPReason != "" {
		return s, bad("mcp-unavailable", e.MCPReason)
	}
	if (len(env.ExecutionProfiles) > 0 || len(env.Grants) > 0) && e.ExecutionReason != "" {
		return s, bad("execution-unavailable", e.ExecutionReason)
	}
	if len(env.Skills) > 32 || len(env.Servers) > 32 || len(env.Tools) > 128 || len(env.Resources) > 64 || len(env.ExecutionProfiles) > 16 || len(env.Grants) > 32 || len(env.TrustedReadOnly) > 256 {
		return s, bad("environment-limit", "会话环境条目超过限制")
	}
	for _, refs := range [][]RevisionRef{env.Skills, env.Servers, env.ExecutionProfiles, env.Grants} {
		seen := map[string]bool{}
		for _, ref := range refs {
			if ref.ID == "" || ref.Revision < 1 || seen[ref.ID] {
				return s, bad("duplicate-environment-ref", "环境能力编号必须唯一且固定具体修订")
			}
			seen[ref.ID] = true
		}
	}
	for _, values := range [][]string{env.Tools, env.TrustedReadOnly} {
		seen := map[string]bool{}
		for _, value := range values {
			if value == "" || seen[value] {
				return s, bad("duplicate-environment-ref", "环境能力别名不能为空或重复")
			}
			seen[value] = true
		}
	}
	serverIDs := map[string]bool{}
	for _, ref := range env.Servers {
		serverIDs[ref.ID] = true
	}
	resourceKeys := map[string]bool{}
	for _, ref := range env.Resources {
		key := ref.ServerID + "\x00" + ref.URI
		if !serverIDs[ref.ServerID] || ref.URI == "" || resourceKeys[key] {
			return s, bad("resource-denied", "资料授权必须唯一且属于已固定的 MCP 服务")
		}
		resourceKeys[key] = true
	}
	for _, ref := range env.ExecutionProfiles {
		if e.Config == nil {
			return s, bad("execution-unavailable", "执行配置未就绪")
		}
		p, err := e.Config.GetProfile(ref.ID, ref.Revision, false)
		if err != nil {
			return s, err
		}
		if ref.Revision < 1 {
			return s, bad("revision-required", "执行配置必须固定具体修订")
		}
		s.Profiles = append(s.Profiles, p)
	}
	for _, ref := range env.Grants {
		if e.Config == nil {
			return s, bad("execution-unavailable", "授权配置未就绪")
		}
		g, err := e.Config.GetGrant(ref.ID, ref.Revision, false)
		if err != nil {
			return s, err
		}
		if ref.Revision < 1 {
			return s, bad("revision-required", "授权必须固定具体修订")
		}
		s.Grants = append(s.Grants, g)
	}
	for index, ref := range env.Skills {
		if e.Skills == nil {
			return s, bad("skill-unavailable", "技能存储未就绪")
		}
		p, err := e.Skills.Get(ref.ID, ref.Revision, false)
		if err != nil {
			return s, err
		}
		if ref.Revision < 1 || ref.Digest != "" && ref.Digest != p.Digest {
			return s, bad("skill-revision", "技能修订或摘要无效")
		}
		ref.Digest = p.Digest
		s.Environment.Skills[index] = ref
		s.SkillSummaries = append(s.SkillSummaries, SkillSummary{Ref: ref, Name: p.Manifest.Name, Description: p.Manifest.Description})
		paths := []string{}
		for _, f := range p.Files {
			paths = append(paths, f.Path)
		}
		parameters, _ := json.Marshal(map[string]any{"type": "object", "additionalProperties": false, "required": []string{"path"}, "properties": map[string]any{"path": map[string]any{"type": "string", "enum": paths}}})
		if modern {
			parameters = skillReadParameters()
		}
		s.Tools = append(s.Tools, Capability{SearchNames: []string{p.Manifest.Name}, Name: capabilityAlias("skill", ref.ID, "load"), Description: "加载技能 " + p.Manifest.Name + " 的 SKILL.md 或参考文件。" + p.Manifest.Description, Parameters: parameters, Source: "skill-load", Ref: ref, ReadOnly: true})

	}
	for index, ref := range env.Servers {
		if e.Servers == nil || e.MCP == nil {
			return s, bad("mcp-unavailable", "MCP 尚未就绪")
		}
		if ref.Revision < 1 {
			return s, bad("revision-required", "MCP 服务必须固定具体修订")
		}
		server, err := e.Servers.Resolve(ref.ID, ref.Revision, false)
		if err != nil {
			return s, err
		}
		if server.Stdio != nil && server.Stdio.GrantID != "" && !runtimeAccessEnabled(ctx) {
			bound := false
			for _, g := range s.Grants {
				bound = bound || (g.ID == server.Stdio.GrantID && g.Revision == server.Stdio.GrantRevision)
			}
			if !bound {
				return s, bad("mcp-grant-denied", "MCP stdio 固定授权必须同时选入会话环境")
			}
		}
		catalog, err := e.Servers.Catalog(ref.ID, ref.Revision, ref.Digest)
		if err != nil {
			return s, err
		}
		ref.Digest = catalog.Digest
		s.Environment.Servers[index] = ref
		for _, t := range catalog.Tools {
			alias := capabilityAlias("mcp", ref.ID, t.Name)
			if !contains(env.Tools, alias) {
				continue
			}
			// 只读权限必须由管理员本地声明，远端 annotations 不构成授权。
			s.Tools = append(s.Tools, Capability{SearchNames: []string{server.Name, t.Name}, Name: alias, Description: t.Description, Parameters: t.InputSchema, OutputSchema: t.OutputSchema, Source: "mcp-tool", Ref: ref, OriginalName: t.Name, CatalogDigest: catalog.Digest, ReadOnly: contains(env.TrustedReadOnly, alias)})
		}
		for _, r := range env.Resources {
			if r.ServerID != ref.ID {
				continue
			}
			found := false
			for _, item := range catalog.Resources {
				if item.URI == r.URI {
					found = true
				}
			}
			if !found {
				return s, bad("resource-not-found", "授权资料不在 MCP 发现目录中")
			}
			s.Tools = append(s.Tools, Capability{Name: capabilityAlias("resource", ref.ID, r.URI), Description: "读取 MCP 资料：" + r.URI, Parameters: emptyParameters(), Source: "mcp-resource", Ref: ref, OriginalName: r.URI, CatalogDigest: catalog.Digest, ReadOnly: true})
		}
		for _, p := range catalog.Prompts {
			props := map[string]any{}
			required := []string{}
			for _, arg := range p.Arguments {
				props[arg.Name] = map[string]any{"type": "string"}
				if arg.Required {
					required = append(required, arg.Name)
				}
			}
			params, _ := json.Marshal(map[string]any{"type": "object", "additionalProperties": false, "properties": props, "required": required})
			s.Materials = append(s.Materials, Capability{Name: capabilityAlias("prompt", ref.ID, p.Name), Description: p.Description, Parameters: params, Source: "mcp-prompt", Ref: ref, OriginalName: p.Name, CatalogDigest: catalog.Digest, ReadOnly: true})
		}
	}
	// 这些 capability 由 harness 自身实现。先注册它们
	// 再校验所选名称，使它们遵循与 MCP 和 skill
	// capability 相同的固定快照路径。
	for _, name := range env.Tools {
		if capability, ok := taskWorkspaceCapability(name); ok {
			if e.Workspaces == nil {
				return s, bad("workspace-unavailable", "任务工作区服务未装配")
			}
			found := false
			for _, existing := range s.Tools {
				found = found || existing.Name == capability.Name
			}
			if !found {
				s.Tools = append(s.Tools, capability)
			}
		}
	}
	for _, name := range env.Tools {
		if allowed(name) || builtinNames[name] {
			continue
		}
		found := false
		for _, c := range s.Tools {
			found = found || c.Name == name
		}
		if !found {
			return s, bad("tool-not-found", "所选工具不在固定能力目录中")
		}
	}
	for _, name := range env.TrustedReadOnly {
		found := (allowed(name) || builtinNames[name]) && contains(env.Tools, name)
		for _, c := range append(append([]Capability{}, s.Tools...), s.Materials...) {
			found = found || c.Name == name
		}
		if !found {
			return s, bad("trusted-tool-not-found", "可信只读声明必须引用环境中已固定的能力")
		}
	}
	raw, err := json.Marshal(s)
	if err != nil || len(raw) > 4<<20 || len(s.Tools) > 256 || len(s.Materials) > 128 {
		return s, bad("snapshot-limit", "能力快照超过 4 MiB、256 个工具或 128 个提示模板的上限")
	}
	return s, nil
}
func (e *Extensions) Validate(c Capability, args json.RawMessage) error {
	if c.Source == "workspace" {
		if err := mcp.Validate(c.Parameters, args); err != nil {
			return err
		}
		return validateTaskWorkspaceArgs(c, args)
	}
	return mcp.Validate(c.Parameters, args)
}

func (e *Extensions) Prepare(ctx context.Context, s CapabilitySnapshot, o Operation) (Operation, error) {
	switch o.Capability.Name {
	case "host_exec":
		plan, err := hostexec.Prepare(ctx, []byte(o.ArgumentsJSON))
		if err != nil {
			return o, bad("host-plan", err.Error())
		}
		o.HostPlan = &plan
		return o, nil
	case "host_process_output", "host_process_cancel":
		return o, nil
	}
	if o.Capability.Metadata.Domain == "cron" {
		if o.Capability.ReadOnly {
			return o, nil
		}
		if e.PrepareCronPlan == nil {
			return o, nil
		}
		plan, err := e.PrepareCronPlan(ctx, o.Capability.Name, []byte(o.ArgumentsJSON))
		if err != nil {
			var invalid *shared.InvalidRequestError
			if errors.As(err, &invalid) && invalid.Status >= 400 && invalid.Status < 500 {
				return o, bad("cron-plan", invalid.Message)
			}
			return o, err
		}
		if plan == nil {
			return o, bad("cron-plan", "缺少定时任务审批计划")
		}
		o.CronPlan = plan
		o.Access = nil
		return o, nil
	}
	if s.AuthorizationMode == AuthorizationOnDemand {
		return e.prepareDemandOperation(ctx, s, o)
	}
	if o.Capability.Source == "mcp-tool" || o.Capability.Source == "mcp-resource" || o.Capability.Source == "mcp-prompt" {
		if e.Servers == nil || e.MCP == nil {
			return o, bad("mcp-unavailable", "MCP 尚未就绪")
		}
		server, err := e.Servers.Resolve(o.Capability.Ref.ID, o.Capability.Ref.Revision, true)
		if err != nil {
			return o, err
		}
		if server.Stdio != nil {
			plan := &ExecutionPlan{Profile: execconfig.Profile{Name: "MCP stdio", Enabled: true, Image: server.Stdio.Image, Runtime: "bash", Command: append([]string(nil), server.Stdio.Command...), TimeoutSeconds: 300, CPUMillis: 1000, MemoryBytes: 512 << 20, PIDs: 128}}
			if server.Stdio.GrantID != "" {
				for _, g := range s.Grants {
					if g.ID == server.Stdio.GrantID && g.Revision == server.Stdio.GrantRevision {
						plan.Grant = copyExecutionGrant(g)
					}
				}
				if plan.Grant == nil {
					return o, bad("mcp-grant-denied", "MCP stdio 授权不在固定环境中")
				}
			}
			o.Execution = plan
		}
	}
	return o, nil
}

func copyExecutionGrant(g execconfig.Grant) *execconfig.Grant {
	g.Directories = append([]execconfig.Directory(nil), g.Directories...)
	g.Network = append([]execconfig.NetworkEndpoint(nil), g.Network...)
	g.PrivateCIDRs = append([]string(nil), g.PrivateCIDRs...)
	g.Resources = append([]execconfig.Resource(nil), g.Resources...)
	return &g
}
func (e *Extensions) Check(ctx context.Context, s CapabilitySnapshot, o Operation) error {
	ctx = mcp.WithScope(ctx, o.ID)
	c := o.Capability
	switch c.Source {
	case "builtin":
		return nil
	case "workspace":
		if e.Workspaces == nil {
			return bad("workspace-unavailable", "任务工作区服务不可用")
		}
		return e.Validate(c, json.RawMessage(o.ArgumentsJSON))
	case "skill-load":
		if e.Skills == nil {
			return bad("skill-unavailable", "技能存储未就绪")
		}
		p, err := e.Skills.Get(c.Ref.ID, c.Ref.Revision, true)
		if err != nil {
			return err
		}
		if p.Digest != c.Ref.Digest {
			return bad("skill-changed", "技能包摘要发生变化")
		}
	case "mcp-tool", "mcp-resource", "mcp-prompt":
		if e.Servers == nil || e.MCP == nil {
			return bad("mcp-unavailable", "MCP 尚未就绪")
		}
		server, err := e.Servers.Resolve(c.Ref.ID, c.Ref.Revision, true)
		if err != nil {
			return err
		}
		prepared, err := e.Prepare(ctx, s, o)
		if err != nil {
			return err
		}
		if state.DigestJSON(prepared.Execution) != state.DigestJSON(o.Execution) {
			return bad("execution-changed", "MCP stdio 容器配置与审批快照不符")
		}
		if server.Stdio != nil {
			if err := tools.Revalidate(ctx); err != nil {
				return err
			}
		}
		return e.MCP.CheckCatalog(ctx, server, c.CatalogDigest)
	default:
		return bad("unknown-capability", "未知能力来源")
	}
	return nil
}

// CloseOperation 结束按操作作用域创建的 MCP stdio 代次。可安全
// 重复调用；HTTP 传输与非 MCP capability 不受影响。
func (e *Extensions) CloseOperation(ctx context.Context, o Operation) error {
	if e == nil || e.MCP == nil || e.Servers == nil || (o.Capability.Source != "mcp-tool" && o.Capability.Source != "mcp-resource" && o.Capability.Source != "mcp-prompt") || o.Execution == nil {
		return nil
	}
	closeCtx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	return e.MCP.CloseServer(mcp.WithScope(closeCtx, o.ID), o.Capability.Ref.ID, o.Capability.Ref.Revision)
}
func contentDigest(raw []byte) string { sum := sha256.Sum256(raw); return hex.EncodeToString(sum[:]) }

// readableBlocks 只把文本送给模型；二进制、链接与其他内容块只保留类型及未读取状态。
func readableBlocks(blocks []json.RawMessage) []any {
	out := []any{}
	for _, raw := range blocks {
		obj, err := jsonvalue.Object(raw)
		if err != nil {
			continue
		}
		kind, _ := obj["type"].(string)
		if text, ok := obj["text"].(string); ok && (kind == "text" || kind == "") {
			out = append(out, map[string]any{"type": "text", "text": text, "uri": obj["uri"]})
		} else {
			out = append(out, map[string]any{"type": kind, "status": "unread"})
		}
	}
	return out
}

func (e *Extensions) ExecuteBackend(ctx context.Context, s CapabilitySnapshot, o Operation) (CapabilityResult, error) {
	ctx = mcp.WithScope(ctx, o.ID)
	var result CapabilityResult
	c := o.Capability
	switch c.Source {
	case "workspace":
		if err := tools.ConsumeBackend(ctx, o.DispatchID); err != nil {
			return result, err
		}
		return e.executeTaskWorkspace(ctx, o)
	case "skill-load":
		if e.Skills == nil {
			return result, bad("skill-unavailable", "技能存储未就绪")
		}
		if err := tools.ConsumeBackend(ctx, o.DispatchID); err != nil {
			return result, err
		}
		var args struct {
			Path string `json:"path"`
		}
		_ = json.Unmarshal([]byte(o.ArgumentsJSON), &args)
		body, err := e.Skills.ReadFile(ctx, c.Ref.ID, c.Ref.Revision, args.Path, int64(DefaultLimits().ResultBytes-1024))
		if err != nil {
			return result, err
		}
		if !utf8.Valid(body) || strings.IndexByte(string(body), 0) >= 0 {
			result.Value, _ = json.Marshal(map[string]any{"path": args.Path, "status": "unread", "reason": "非文本资源"})
		} else {
			result.Value, _ = json.Marshal(map[string]any{"path": args.Path, "text": string(body)})
		}
		result.Context = &ContextItem{Source: c.Source, Ref: c.Ref, Path: args.Path, Digest: contentDigest(body)}
		return result, nil
	case "mcp-tool", "mcp-resource", "mcp-prompt":
		if e.Servers == nil || e.MCP == nil {
			return result, bad("mcp-unavailable", "MCP 尚未就绪")
		}
		server, err := e.Servers.Resolve(c.Ref.ID, c.Ref.Revision, true)
		if err != nil {
			return result, err
		}
		if server.Stdio == nil {
			if err := tools.ConsumeBackend(ctx, o.DispatchID); err != nil {
				return result, err
			}
		}
		switch c.Source {
		case "mcp-tool":
			value, callErr := e.MCP.CallTool(ctx, server, mcp.Call{RequestID: o.DispatchID, Name: c.OriginalName, Arguments: json.RawMessage(o.ArgumentsJSON), InputSchema: c.Parameters, OutputSchema: c.OutputSchema})
			err = callErr
			if err == nil {
				result.Value, _ = json.Marshal(map[string]any{"content": readableBlocks(value.Content), "structuredContent": value.StructuredContent, "isError": value.IsError})
				if value.IsError {
					result.BusinessError = &Failure{Code: "mcp-tool-error", Message: "MCP 工具返回业务错误"}
				}
			}
		case "mcp-resource":
			value, callErr := e.MCP.ReadResource(ctx, server, o.DispatchID, c.OriginalName)
			err = callErr
			if err == nil {
				result.Value, _ = json.Marshal(map[string]any{"contents": readableBlocks(value.Contents)})
			}
		case "mcp-prompt":
			var args map[string]string
			if json.Unmarshal([]byte(o.ArgumentsJSON), &args) != nil {
				return result, bad("invalid-prompt", "提示模板参数必须是字符串")
			}
			value, callErr := e.MCP.GetPrompt(ctx, server, o.DispatchID, c.OriginalName, args)
			err = callErr
			if err == nil {
				materials := []any{}
				for _, message := range value.Messages {
					materials = append(materials, map[string]any{"sourceRole": message.Role, "content": readableBlocks([]json.RawMessage{message.Content})})
				}
				result.Value, _ = json.Marshal(map[string]any{"description": value.Description, "templateMaterials": materials})
			}
		}
		if err != nil {
			var me *mcp.Error
			if errors.As(err, &me) {
				result.Unknown = me.OutcomeUnknown
			}
			return result, err
		}
		// 服务若回显自身静态凭据，也不能使凭据进入持久事实。
		secrets := []string{server.Credential}
		if server.Stdio != nil {
			for _, v := range server.Stdio.Environment {
				secrets = append(secrets, v)
			}
		}
		result.Value, err = redactResult(result.Value, secrets)
		if err != nil {
			return CapabilityResult{}, bad("invalid-result", "MCP 结果不是有效 JSON")
		}
		if c.Source != "mcp-tool" {
			result.Context = &ContextItem{Source: c.Source, Ref: c.Ref, Path: c.OriginalName, Digest: contentDigest(result.Value)}
		}
		return result, nil
	}
	return result, bad("unknown-capability", "未知能力来源")
}

// 只改 JSON 字符串；凭据等于 true 或数字时也不能破坏布尔和数值令牌。
func redactResult(raw json.RawMessage, secrets []string) (json.RawMessage, error) {
	value, err := jsonvalue.Decode(raw)
	if err != nil {
		return nil, err
	}
	redact := func(text string) string {
		for _, secret := range secrets {
			if secret != "" {
				text = strings.ReplaceAll(text, secret, "[凭据已隐藏]")
			}
		}
		return text
	}
	var walk func(any) any
	walk = func(v any) any {
		switch typed := v.(type) {
		case string:
			return redact(typed)
		case []any:
			for i, item := range typed {
				typed[i] = walk(item)
			}
			return typed
		case map[string]any:
			out := map[string]any{}
			for key, item := range typed {
				out[redact(key)] = walk(item)
			}
			return out
		default:
			return v
		}
	}
	return json.Marshal(walk(value))
}
