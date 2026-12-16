// Package tools 把 Elysian 现有的域能力封装成 kardia（Cordis 的 Go 移植）可以
// 管理的插件与工具，供面板 HTTP 路由与 Agent 共用。
//
// 本包是库层：不接入 internal/app、不注册 HTTP 路由、不改动 kardia 与任何域包。
// 宿主负责构造域对象、装载插件、持有 fiber 并在退出
// 时销毁。
//
// 装载形态：
//
//	root := kardia.NewContext()
//	fibers, err := tools.Install(ctx, root, tools.Plugin, docker.Plugin(deps, cfg))
//	registry, err := tools.RegistryFrom(root)
//	value, err := registry.Execute(root, "docker_containers_list", nil)
//
// 对需要统一持有 root 与生命周期的宿主接缝，也可直接使用 Runtime：
//
//	runtime, err := tools.NewRuntime(ctx, docker.Plugin(deps, cfg))
//	value, err := runtime.Execute(ctx, "docker_containers_list", nil)
//	defer runtime.Close(context.Background())
//
// Install 按依赖顺序装载并检查 FiberActive，失败逆序回滚。直接 Register 的条目
// 归注册表所有，RegisterAll 的条目归能力插件所有；撤销或卸载后，保留的处理器
// 引用也不可继续执行。已经进入域对象的请求依靠调用方 Lifetime 协作取消。
// 参数与模式以独立快照传递；JSON Schema 显式导出 additionalProperties=false。
// Registry 描述符是原生工具公开 schema 的来源。Harness 按可见性筛选，
// 在接受 Run 时固定定义和摘要，并据此核验派发。已发布定义的兼容规则由
// harness/catalogfrozen 保存。
// Runtime 只管理进入 tools.Registry 的插件；任务工作区与 Bash 需要审批、
// 工作区版本和受限执行容器，因此由 harness 固定快照后调用 execution.Executor，
// 不把宿主路径或 Docker socket 注入工具处理器。
//
// 三条约定贯穿全部能力子包：
//
//  1. 服务方法的首参恒为调用点 Context（use site）。经 Registry.Execute 调用时，
//     登记包装器以能力提供者作为影子定义点，并保留调用方生命周期。
//  2. 域对象一律由宿主经各子包的 Deps 注入；本层不构造任何自带常驻 goroutine、
//     打开 SQLite 句柄或 fork 子进程的域对象。域资源的生命周期归宿主，
//     能力插件拥有工具注册和调用作用域。
//  3. 风险与审批不在本层裁决：描述符不带风险等级，本层只透传 tools/pre-execute
//     的拒绝，参数不合法、服务未提供、依赖缺项一律失败闭合。
//
// 每个能力子包至多依赖自己的业务域，跨域接口由 internal/seam 提供。
// 新增能力子包须登记到 internal/archguard 的能力表，由 imports_test.go 校验。
package tools
