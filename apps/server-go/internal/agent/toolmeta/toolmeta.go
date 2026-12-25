// Package toolmeta 保存注册表与 Harness 策略共用的工具名。
package toolmeta

import "slices"

// 批量任务只接受固定的无参数只读查询。
var batch = [...]string{"docker_containers_list", "docker_images_list", "docker_context_view"}

func BatchNames() []string { return slices.Clone(batch[:]) }

func BatchAllowed(name string) bool { return slices.Contains(batch[:], name) }

const (
	DatabaseInstanceCheck  = "database_instance_check"
	DatabaseLogicalDelete  = "database_logical_delete"
	DatabaseInstanceDelete = "database_instance_delete"
)
