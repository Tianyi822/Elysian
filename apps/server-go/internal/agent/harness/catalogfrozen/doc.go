// Package catalogfrozen 核对 Run 固定的内置工具定义与当前注册的定义。
// live.json 仅保存当前审核基线。变更工具的公开定义或行为时递增
// Metadata.Version，在开发容器运行 go test ./internal/agent/harness
// -run '^TestCatalogFrozenCurrent$' -update 并审查差异。退役条目需显式移除。
package catalogfrozen
