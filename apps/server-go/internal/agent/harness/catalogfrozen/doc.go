// Package catalogfrozen 将已发布的内置 Agent 工具目录保存为
// 内嵌、可审查的数据。历史条目只追加，并以
// 工具名加完整公共 schema 的摘要为键。历史
// 操作仅在其保存的 capability 能重建该摘要、
// 参数能通过已保存 schema 且其 handler 版本
// 明确列在 AcceptedCurrent 中时才被接受。
//
// 更新流程：
//
//  1. 变更 descriptor 或 handler 行为时，修改描述符并递增 Metadata.Version。
//     版本相同但 schema 漂移将被拒绝。
//  2. 在 apps/server-go 下运行 `go test ./internal/agent/harness -run TestCatalogFrozen -update`。
//     审查当前与历史的 JSON 差异。
//  3. 只有在审查 frozen-handler 契约并确认 handler 仍遵守
//     旧操作语义后，才向 AcceptedCurrent 添加新的 handler 版本。
//     绝不删除或改写已发布的历史
//     条目。
//  4. 运行冻结目录与 handler 契约测试，然后运行仓库的
//     Go 开发容器门禁。
//
// 文件工具模板单独存放，因为其旧的 root enum 是
// 一个已从当前 descriptor 移除的逐操作 grant。它们
// 仅对旧授权快照有效，并且只有在移除
// 该 enum 后能得到精确的已发布模板摘要时才被接受。
package catalogfrozen
