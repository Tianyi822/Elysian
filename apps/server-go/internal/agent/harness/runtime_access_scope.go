package harness

import (
	"context"
	"errors"
	"fmt"
	"path/filepath"
	"sort"
	"strings"

	"elysian/server/internal/agent/execution"
	execconfig "elysian/server/internal/agent/execution/config"
	hstate "elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/jsonvalue"
	"elysian/server/internal/agent/tools"
)

func (e *Extensions) prepareDemandOperation(ctx context.Context, s CapabilitySnapshot, o Operation) (Operation, error) {
	// Once prepared, preserve the exact proposed image and root identity through approval and restart.
	if o.Access != nil {
		if hstate.AccessDigest(o) != o.Access.Digest {
			return o, bad("access-changed", "运行时授权请求内容已变化")
		}
		return o, nil
	}
	c := o.Capability
	isMCP := strings.HasPrefix(c.Source, "mcp-")
	isFile := c.Source == "builtin" && c.Metadata.ResourceType == "filesystem"
	if !isMCP && !isFile && (c.Source != "builtin" || c.ReadOnly) {
		return o, nil
	}
	if c.Metadata.Exposure != "" && c.Metadata.Exposure != "agent" {
		return o, bad("tool-human-required", "该操作必须通过人工管理入口执行")
	}
	a := &AccessRequest{Revision: 1, Kind: "platform", Directories: []execconfig.Directory{}, Network: []execconfig.NetworkEndpoint{}, PrivateCIDRs: []string{}, Resources: []execconfig.Resource{}, SessionAllowed: s.PolicyVersion != PermissionPolicyVersion}
	args, err := jsonvalue.Object([]byte(o.ArgumentsJSON))
	if err != nil {
		return o, err
	}
	grant := execconfig.Grant{ID: "authorization-" + o.ID, Revision: 1, Name: "运行时授权", Enabled: true}
	if isMCP {
		a.Kind = "mcp"
		if e.Servers == nil {
			return o, bad("mcp-unavailable", "MCP 配置不可用")
		}
		server, readErr := e.Servers.Resolve(c.Ref.ID, c.Ref.Revision, true)
		if readErr != nil {
			return o, readErr
		}
		a.Reason = fmt.Sprintf("使用 MCP 服务「%s」修订 %d 的「%s」，仅匹配当前工具的完整参数。", server.Name, server.Revision, c.OriginalName)
		if server.Stdio != nil {
			if e.Executor == nil {
				return o, bad("execution-unavailable", "MCP 容器执行器不可用")
			}
			if requested := server.Stdio.RequestedAccess; requested != nil {
				grant.Directories = requested.Directories
				grant.Network = requested.Network
				grant.PrivateCIDRs = requested.PrivateCIDRs
			}
			if server.Stdio.GrantID != "" {
				if e.Config == nil {
					return o, bad("grant-unavailable", "旧 MCP 授权配置不可用")
				}
				old, readErr := e.Config.GetGrant(server.Stdio.GrantID, server.Stdio.GrantRevision, true)
				if readErr != nil {
					return o, readErr
				}
				grant.Directories, grant.Network, grant.PrivateCIDRs = old.Directories, old.Network, old.PrivateCIDRs
			}
			env, resolveErr := e.Executor.ResolveMCPRuntime(ctx, server.Stdio.Image)
			if resolveErr != nil {
				return o, resolveErr
			}
			env.Profile.Command = append([]string{}, server.Stdio.Command...)
			o.Execution = &ExecutionPlan{Profile: env.Profile}
			a.Runtime = &AccessRuntime{Name: env.Profile.Name, Image: env.Profile.Image, Platform: env.Platform, RequiresDownload: env.RequiresDownload}
		}
	} else if isFile {
		a.Kind = "file"
		root, _ := args[c.Metadata.ResourceKeyArgument].(string)
		access := "ro"
		if !c.ReadOnly {
			access = "rw"
		}
		if !filepath.IsAbs(root) || filepath.Clean(root) != root {
			return o, bad("invalid-access", "文件根必须是规范的业务绝对路径")
		}
		grant.Directories = []execconfig.Directory{{Path: root, Access: access}}
		if e.InspectFileRoot == nil {
			return o, bad("files-unavailable", "文件目录校验服务不可用")
		}
		identity, inspectErr := e.InspectFileRoot(ctx, root, !c.ReadOnly)
		if inspectErr != nil {
			return o, inspectErr
		}
		o.FileRoot = &identity
	} else {
		id, _ := args[c.Metadata.ResourceKeyArgument].(string)
		if c.Metadata.ResourceType == "" || id == "" || id == "*" {
			return o, bad("resource-denied", "平台操作必须绑定明确的资源对象")
		}
		grant.Resources = []execconfig.Resource{{Domain: c.Metadata.ResourceType, ID: id, Access: "write"}}
	}
	if len(grant.Directories)+len(grant.Network)+len(grant.Resources)+len(grant.PrivateCIDRs) > 0 {
		if err = execconfig.ValidateGrant(grant, e.MountRoot); err != nil {
			return o, err
		}
	}
	if o.Execution != nil {
		o.Execution.Grant = &grant
	}
	a.Directories = append(a.Directories, grant.Directories...)
	a.Network = append(a.Network, grant.Network...)
	a.PrivateCIDRs = append(a.PrivateCIDRs, grant.PrivateCIDRs...)
	a.Resources = append(a.Resources, grant.Resources...)
	o.Access = a
	a.ScopeKey, err = accessScopeKey(o)
	if err != nil {
		return o, err
	}
	a.Digest = hstate.AccessDigest(o)
	return o, nil
}
func accessScopeKey(o Operation) (string, error) {
	a := *o.Access
	a.Digest = ""
	a.ScopeKey = ""
	a.Revision = 0
	a.Reason = ""
	if a.Runtime != nil {
		r := *a.Runtime
		r.RequiresDownload = false
		a.Runtime = &r
	}
	// Scope order is irrelevant for permission equality, while operation payload keeps mount order.
	a.Directories = append([]execconfig.Directory{}, a.Directories...)
	sort.Slice(a.Directories, func(i, j int) bool { return a.Directories[i].Path < a.Directories[j].Path })
	a.Network = append([]execconfig.NetworkEndpoint{}, a.Network...)
	sort.Slice(a.Network, func(i, j int) bool { return hstate.DigestJSON(a.Network[i]) < hstate.DigestJSON(a.Network[j]) })
	a.PrivateCIDRs = append([]string{}, a.PrivateCIDRs...)
	sort.Strings(a.PrivateCIDRs)
	argsDigest := ""
	if a.Kind == "mcp" {
		raw, err := jsonvalue.Canonical([]byte(o.ArgumentsJSON))
		if err != nil {
			return "", bad("invalid-arguments", "无法规范化 MCP 工具参数")
		}
		argsDigest = contentDigest(raw)
	}
	tool := o.Capability.Name
	ref, catalog := o.Capability.Ref, o.Capability.CatalogDigest
	var profile *execconfig.Profile
	if o.Execution != nil {
		value := o.Execution.Profile
		value.ID, value.Name, value.CreatedAt = "", "", ""
		value.Revision, value.Enabled = 0, false
		value.TimeoutSeconds = 0
		profile = &value
	}
	return hstate.DigestJSON(struct {
		Profile            *execconfig.Profile
		Tool               string
		Ref                RevisionRef
		Catalog, Arguments string
		Access             AccessRequest
		FileRoot           *FileRootIdentity
	}{profile, tool, ref, catalog, argsDigest, a, o.FileRoot}), nil
}

func accessSnapshot(s CapabilitySnapshot, o Operation) CapabilitySnapshot {
	if s.AuthorizationMode != AuthorizationOnDemand || o.Access == nil {
		return s
	}
	s.Grants = []execconfig.Grant{{Enabled: true, Directories: o.Access.Directories, Network: o.Access.Network, PrivateCIDRs: o.Access.PrivateCIDRs, Resources: o.Access.Resources}}
	return s
}

// RuntimeExecutionAuthorization reads only the opaque, verified dispatch payload.
func RuntimeExecutionAuthorization(ctx context.Context, dispatchID string) (*execution.RuntimeAuthorization, error) {
	o, ok := tools.Payload(ctx).(Operation)
	if !ok {
		return probeRuntimeExecutionAuthorization(ctx, dispatchID)
	}
	if o.Access == nil {
		return nil, nil
	}
	if o.DispatchID != dispatchID || o.Authorization == nil || o.Authorization.Digest != o.Access.Digest || hstate.AccessDigest(o) != o.Access.Digest {
		return nil, errors.New("运行时执行缺少匹配的已确认授权")
	}
	if o.Execution == nil {
		return nil, nil
	}
	auth := &execution.RuntimeAuthorization{ID: o.ID, DispatchID: dispatchID, ScopeID: o.DispatchID, Profile: o.Execution.Profile, Grant: o.Execution.Grant, Platform: o.Access.Runtime.Platform}
	if strings.HasPrefix(o.Capability.Source, "mcp-") {
		auth.ScopeID = o.ID
		auth.ServerID = o.Capability.Ref.ID
		auth.ServerRevision = o.Capability.Ref.Revision
		auth.CatalogDigest = o.Capability.CatalogDigest
	}
	if !strings.HasPrefix(o.Capability.Source, "mcp-") {
		return nil, errors.New("仅 MCP 可使用容器执行")
	}
	auth.Command = append([]string{}, o.Execution.Profile.Command...)
	return auth, nil
}
