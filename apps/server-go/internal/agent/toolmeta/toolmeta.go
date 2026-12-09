// Package toolmeta holds tool names shared by the registry and Harness policies.
package toolmeta

import "slices"

// The order is the fallback environment order for old tool-batch catalogs.
var legacyBatch = [...]string{
	"docker_containers_list", "docker_images_list", "docker_policy_view", "docker_self_container",
}

func LegacyBatchNames() []string { return slices.Clone(legacyBatch[:]) }

func LegacyBatchAllowed(name string) bool { return slices.Contains(legacyBatch[:], name) }

var retiredPlatform = map[string]string{
	"docker_container_start":    "docker_container_power",
	"docker_container_stop":     "docker_container_power",
	"docker_container_restart":  "docker_container_power",
	"docker_policy_view":        "docker_context_view",
	"docker_self_container":     "docker_context_view",
	"website_start":             "docker_container_power",
	"website_stop":              "docker_container_power",
	"website_source_analysis":   "website_source_get",
	"website_deployment_logs":   "website_deployment_get",
	"docker_image_pull_logs":    "docker_image_pull_get",
	"registry_host_check":       "docker_registry_probe",
	"app_build_logs":            "build_get",
	"app_directory":             "app_lookup",
	"app_workspace_remove_file": "app_workspace_write",
	"platform_memory":           "platform_sample",
	"platform_metrics":          "platform_sample",
}

func PlatformReplacement(name string) (string, bool) {
	replacement, retired := retiredPlatform[name]
	return replacement, retired
}

const (
	DatabaseInstanceCheck  = "database_instance_check"
	DatabaseLogicalDelete  = "database_logical_delete"
	DatabaseInstanceDelete = "database_instance_delete"

	DatabaseList            = "database_list"
	DatabaseMetadata        = "database_metadata"
	DatabaseMetrics         = "database_metrics"
	DatabaseDiscover        = "database_discover"
	DatabaseCreate          = "database_create"
	DatabaseReconcile       = "database_reconcile"
	DatabaseRemove          = "database_remove"
	DatabaseContainerRemove = "database_container_remove"
	DatabaseStart           = "database_start"
	DatabaseStop            = "database_stop"
	DatabaseTaskStatus      = "database_task_status"
	DatabaseTaskLogs        = "database_task_logs"
	DatabaseTaskCancel      = "database_task_cancel"
)

func RetiredDatabase(name string) bool {
	switch name {
	case DatabaseList, DatabaseMetadata, DatabaseMetrics, DatabaseDiscover,
		DatabaseCreate, DatabaseReconcile, DatabaseRemove, DatabaseContainerRemove,
		DatabaseStart, DatabaseStop, DatabaseTaskStatus, DatabaseTaskLogs, DatabaseTaskCancel:
		return true
	}
	return false
}
