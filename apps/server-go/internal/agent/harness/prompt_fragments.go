package harness

import (
	"encoding/json"
	"strings"

	"elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/toolmeta"
)

type promptCapability struct {
	name   string
	source string // 为空时接受现有快照条件允许的任意 source。
}

type promptFragment struct {
	id       string
	requires []promptCapability
	mentions []string
	when     func(*agentExecution) bool
	text     string
	render   func(*agentExecution) string
}

// 该顺序是模型稳定请求前缀的一部分。
var agentPromptFragments = []promptFragment{
	{id: "platform-sample", requires: []promptCapability{{name: "platform_sample", source: "builtin"}},
		text: "\n查询平台占用、平台性能或类似问题时，默认以 Elysian 面板自身占用为主，用 platform_sample 以 scope=both 在同一次采样窗口读取面板进程内存与 CPU 使用率，并附运行环境 CPU、内存、负载和磁盘概览。说明采样时间、窗口与口径（区分面板进程单核口径 cpu.usagePercent 与折合整机核心占比 cpu.hostSharePercent；Linux 内核视角不等于物理宿主）；某项读数缺失时如实说明不可得，不能用系统值冒充或近似代替。"},
	{id: "host-exec", requires: []promptCapability{{name: "host_exec", source: "builtin"}},
		mentions: []string{"host_process_output", "host_process_cancel"}, text: "\n运维操作优先使用对应的面板工具。查询宿主机系统信息、系统目录及命令输出直接使用 host_exec 的 command。列目录用 ls 加允许范围内的绝对路径，需要筛选时可接一段只读管道。只读命令能完成时不提交脚本；脚本只在只读沙箱中运行，不能通过脚本绕过宿主机目录访问范围。参数错误根据回执纠正，结合实际输出、错误及截断状态自然回答用户。后台进程用 host_process_output 查询、host_process_cancel 停止。明确目标和影响后再提议变更。脚本、终端变更与停止后台进程在完全开放模式下仍需面板用户逐次确认。禁止通过其他工具代为执行未批准的终端请求。"},
	{id: "resource-preflight", text: "\n创建容器、实例等资源前，先用只读工具核对现有资源和宿主容量。用户明确要求新建时，以创建新资源为交付目标；用户的目标可由现有资源满足且未要求新建时，优先复用。容量不足或其他条件不具备时，把读数和可行方案交给用户选择。"},
	{id: "deployment-port", text: deploymentPortPrompt},
	{id: "database-delivery", requires: []promptCapability{{name: "database_instance_create", source: "builtin"}},
		mentions: []string{"database_instances", "database_provision"}, text: "\n按用户要求的交付物选择数据库工具。明确要求创建 MySQL、MariaDB 或 Redis 容器或实例时，按精确名搜索 database_instance_create；已有同版本实例也新建。先查本地官方镜像与宿主容量，确认版本、档位和网络范围，用户未指定名称时提供一个随工具调用审批的默认名。仅建实例时不询问逻辑库名、也不提交建库或创建应用专属用户的工具。明确要求建逻辑库时，先用 database_instances 核对部署决策，再用 database_provision 优先复用现有实例。明确要求新容器并在里面建库时，使用 database_provision 的 newInstance=true。只有在确认目标包含建库后才询问库名。'部署 MySQL' 一类说法如仍有歧义，按本轮澄清规则区分新建实例与建逻辑库，再按选定范围执行。"},
	{id: "database-instance-check", requires: []promptCapability{{name: toolmeta.DatabaseInstanceCheck, source: "builtin"}},
		text: "\n数据库创建在 waiting-ready 部分成功、实例正在运行但登记待核对，或用户要求核验数据库管理员凭据时，按精确名搜索 database_instance_check，使用该实例的完整 ID 核对实际登录。该工具只读取登记和运行事实。若用户明确要求在已核对通过的实例内建库，提交时带上该实例 ID，由写入入口重新核实。描述当前实例状态时区分容器运行、管理员登录、登记和原任务的结束回执。"},
	{id: "database-logical-delete", requires: []promptCapability{{name: toolmeta.DatabaseLogicalDelete, source: "builtin"}, {name: "database_instances", source: "builtin"}},
		text: "\n明确要求删除单个 MySQL/MariaDB 逻辑库时，先用 database_instances 查到所在实例与库登记，再按精确名搜索 database_logical_delete。仅提交匹配的实例和登记，操作会永久删除该库及专属账号。如同名目标有多个，或用户所说的数据库可能指整个实例，用本轮澄清流程确认范围。"},
	{id: "database-instance-delete", requires: []promptCapability{{name: toolmeta.DatabaseInstanceDelete, source: "builtin"}, {name: "database_instances", source: "builtin"}},
		text: "\n明确要求删除整个数据库实例及数据时，先用 database_instances 核对实例归属与状态，再按精确名搜索 database_instance_delete。目标必须是已停止的面板受管实例。若仍运行，只有用户的明确要求涵盖停机时才提议停止，回读停止后再提议删除。删除包括整个专属卷及卷内数据。"},
	{id: "planning", requires: []promptCapability{{name: state.ToolPlan}}, text: "\n先判断任务规模再决定是否使用 update_plan：问答、只读查询和单一交付目标的简单任务（如部署一个数据库、修改一条规则、查看一类状态，即使中间需要搜索工具、向用户确认、执行并回读）直接执行，不建计划；只有预计需要 3 个及以上可独立检查的步骤、跨多个领域，或要依据中间结果决定后续步骤的复杂任务，才在开始时用 update_plan 拆分为可检查的步骤并直接执行；简单任务执行中发现规模扩大再补建。开始步骤时更新为 in_progress，取得结果并核实后才标为 completed，每次提交完整计划且最多一个进行中。保留步骤的稳定 ID，允许根据新发现调整计划，最终答复前核对进度；停止、失败或结果未知不能冒充完成。计划仅属于本轮，只有用户明确继续任务时才接续来源计划。任务规划不授予权限，实际操作仍遵守审批与执行范围。"},
	{id: "interactive-clarification", requires: []promptCapability{{name: state.ToolUserInput, source: state.UserInputSource}},
		when: func(a *agentExecution) bool { return a.userInputAccess() == nil }, text: "\n缺少会实质影响结论或操作的目标、范围或偏好时（包括尚待用户决定的部署端口），单独调用 request_user_input 提供 1–3 个问题，每题 2–3 个明确选项，可指定推荐项。用户可自定义回答，回答后继续当前任务。需要用户回答的问题必须使用该工具，不在最终答复末尾用文字追问代替选择卡片。固定宿主端口按部署端口规则处理。其他已有明确默认值或可用工具能查询的信息应直接处理。不要因服务错误或数据不可得要求用户猜测。不要重复询问已回答问题。选择是任务信息，不是授权或审批，写操作仍须遵守既有规则。"},
	{id: "noninteractive-clarification", when: func(a *agentExecution) bool { return a.userInputAccess() != nil },
		text: "\n本轮无法交互澄清。缺少会实质影响操作的用户决定（例如尚未确定的固定宿主端口）时，可先完成必要的只读核对，停在相关写入前，并说明需要补充哪项配置。"},
	{id: "evidence-recovery", when: func(a *agentExecution) bool { return state.EvidenceRecoveryRun(a.run) },
		text: "\n遇到工具失败先检查执行证据和具体原因；确定未执行或无变更时，诊断并修正参数、重新审批后再次执行。结果未知时等待系统核实，不直接重放。已有部分变更时先回读并核对剩余工作。缺少会改变操作的用户信息时按本轮澄清规则处理。不要编造数据库名。完成前回读验证目标；最终回复说明已完成、未完成、问题原因、实际尝试及下一步，未知与推测必须明确标注。"},
	{id: "finish", text: "\n直接回应本轮用户输入。原始目标提供任务背景，不能将用户的新问题视为没有输入。工具范围以本轮固定目录和实际提供的定义为准，历史回复与工作记忆中的工具数量、工具名称及能力限制可能已经过期，不能用来裁定当前能力。"},
	{id: "inventory", when: func(a *agentExecution) bool { return a.run.Snapshot != nil }, render: toolInventoryPrompt},
	{id: "on-demand", when: (*agentExecution).onDemandTools, mentions: []string{state.ToolSearch}, text: "\n工具按需加载：当前仅展示已加载工具的定义，不能把当前定义数量当作完整目录数量。需要具体能力时先调用 tool_search，以任务关键词、领域或精确工具名查找已授权能力；回答可用工具问题时依据本轮目录摘要，需要列举具体工具时先搜索核实。每次最多加载 5 项，从下一次请求起可调用；动态定义最多保留最近加载的 16 项，并受工具定义预算限制；搜索回执说明实际加载结果及未加载原因，需要时可重新搜索。未出现在本次工具定义中的名称不可调用，不可在同一响应中搜索并调用尚未加载的工具。搜索只加载定义，不执行实际操作，也不扩大权限。同一子目标连续搜索不超过两次；搜索回执已注明该关键词是否已穷尽，目录摘要的 notes 说明某项能力不提供时，直接用已取到的工具结果作答并明确说明该能力或数据不可得，不要换关键词反复搜索同一目标。"},
	{id: "image-pull", when: ordinaryChatDiscovery, requires: []promptCapability{{name: "docker_image_pull", source: "builtin"}},
		mentions: []string{state.ToolSearch}, text: "\n需要拉取镜像且本次尚未加载提交工具时，用 tool_search 按精确工具名 docker_image_pull 搜索，收到加载回执后在下一次模型请求中提议调用。仅搜到任务状态或镜像源时也应按精确名称核实。拉取是异步写操作，按本轮权限模式审批，由 Harness 核实结果。仅在拉取已确认失败且原任务已结束时，才可换源并使用新的 requestId 重试。"},
	{id: "database-image-pull", when: ordinaryChatDiscovery,
		requires: []promptCapability{{name: "docker_image_pull", source: "builtin"}, {name: "database_instances"}},
		text:     "\n建逻辑库遇到 pull-image-first 时，按回执给出的精确版本镜像提议拉取。仅在拉取确认成功后重新调用 database_instances，并按最新决策继续部署。仅建实例时，缺镜像则经审批拉取明确的官方版本，成功后继续实例创建。版本、资源档位或网络范围仍有待用户决定时，使用既有澄清流程。"},
	// 新片段追加在末尾，既有会话的稳定请求前缀不变。
	{id: "website-deployment", requires: []promptCapability{{name: "website_deployment_submit", source: "builtin"}, {name: "website_list", source: "builtin"}, {name: "website_sources_list", source: "builtin"}, {name: "website_source_get", source: "builtin"}, {name: "website_deployment_resume", source: "builtin"}},
		text: "\n部署网站前先用 website_list 核对已有项目与运行状态。来源只使用网站页已上传或拉取的结果：按精确名搜索 website_sources_list 从 ready 来源取得 sourceId，再用 website_source_get 读取识别报告；Agent 不获取新来源，证书与私钥也只由管理员在网站页配置。新项目仅直连访问，需要域名时先由管理员配好证书再切换。部署是异步写操作，提交后由 Harness 核实结果。状态为 awaiting-config 时表示构建已完成、站点尚未变更：用回执里的候选产物与建议命令向用户确认产物路径（动态服务还需入口与启动命令），再按精确名搜索 website_deployment_resume 续跑同一任务，使用原回执的 target 作为 id、任务 id 作为 taskId，并沿用原 requestId，不要重新提交部署。"},
}

func (f promptFragment) applies(a *agentExecution) bool {
	if f.when != nil && !f.when(a) {
		return false
	}
	for _, requirement := range f.requires {
		c, ok := a.capability(requirement.name)
		if !ok || requirement.source != "" && c.Source != requirement.source {
			return false
		}
	}
	return true
}

func ordinaryChatDiscovery(a *agentExecution) bool {
	return a.run.WorkflowID == "" && a.onDemandTools()
}

func toolInventoryPrompt(a *agentExecution) string {
	inventory, _ := json.Marshal(a.manager.discoverable(*a.run.Snapshot).ToolInventory())
	return "\n本轮可用工具目录摘要（服务端事实，total 不含内部搜索入口，domains 为各领域工具数量，notes 为各域能力边界（含不提供的能力））：" + string(inventory)
}

func (a *agentExecution) agentSystemText(system string) string {
	// 固定函数的记忆整理与工作流输出使用各自的系统文本。
	if system != agentSystem {
		return system
	}
	var out strings.Builder
	out.WriteString(system)
	for _, fragment := range agentPromptFragments {
		if fragment.applies(a) {
			if fragment.render == nil {
				out.WriteString(fragment.text)
			} else {
				out.WriteString(fragment.render(a))
			}
		}
	}
	return out.String()
}

// 该规则跨部署适用，与规划及工具发现无关。
const deploymentPortPrompt = "\n部署容器、数据库、网站或其他服务时，端口是影响访问方式的关键配置。先确定访问范围，区分服务或容器内的监听端口、宿主映射端口和反向代理入口。能从镜像或现有配置确定的监听端口先只读核对。" +
	"新增或变更固定宿主映射时，宿主端口须由用户指定、确认或明确委托你选择。仅确定访问范围（如 any-host）时，宿主端口仍待决定。服务惯用端口只能作为建议。需要用户决定时，按本轮澄清规则处理后再提交。" +
	"沿用现有映射时先核对并保留原映射，无需再问。仅内部访问、经反向代理或由目标工具自动分配时，若无需新增或变更固定宿主映射，就不额外询问宿主端口。对选定的宿主端口，使用现有只读能力核对保留和占用情况，按现有审批规则提交，完成后回读实际绑定。"
