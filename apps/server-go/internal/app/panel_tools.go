package app

import (
	"context"
	"errors"
	"net/http"

	"elysian/server/internal/agent/tools"
	"elysian/server/internal/auth"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared/randomid"
)

func panelTools(runtime *tools.Runtime, authority *tools.Authority) func(http.Handler) http.Handler {
	return func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			session, ok := auth.VerifiedSession(r.Context())
			if !ok {
				next.ServeHTTP(w, r)
				return
			}
			invoke := func(ctx context.Context, name string, args map[string]any) (any, error) {
				switch name {
				case "website_list", "website_access_set", "website_rollback", "website_source_get", "website_deployment_submit", "website_deployments_list", "website_deployment_get", "website_deployment_cancel", "website_deployment_logs":
				case "app_workspace_create", "app_workspace_remove", "app_workspace_write", "app_build_preview", "app_build_submit", "workspace_read_file", "workspace_list_files", "compose_check":
				case "file_copy", "file_move", "firewall_snapshot", "firewall_rule_ensure", "security_snapshot", "database_provision", "database_instance_create", "database_instance_delete", "database_logical_delete":
				case "docker_image_pull", "docker_container_create_service", "docker_context_view":
				case "docker_container_remove", "docker_image_remove", "docker_registry_list", "docker_registry_probe", "docker_image_search", "docker_image_tags":
				case "docker_containers_list", "docker_images_list", "docker_container_power":
				case "database_instances", "app_list", "app_lookup", "build_list", "build_get", "build_cancel", "app_build_logs", "file_list", "logs_read":
				case "website_start", "website_stop", "website_logs", "website_remove", "website_runtimes", "firewall_ip_unblock":
				case "docker_container_recreate_preview", "docker_container_recreate":
				case "platform_sample", "platform_dependencies", "security_users", "security_login_records", "panel_info", "panel_update_check", "panel_update_history":
				default:
					return nil, errors.New("未登记的面板操作")
				}
				id := randomid.UUIDv4()
				binding, err := tools.NewDispatchBinding("", id, id, name, args, tools.GlobalCatalogID)
				if err != nil {
					return nil, err
				}
				ctx = seam.WithPanelScope(ctx, session.ID)
				authorized, err := authority.Authorize(ctx, binding, tools.PanelCaller{Username: session.Username}, func(ctx context.Context) error { return ctx.Err() })
				if err != nil {
					return nil, err
				}
				return runtime.Execute(authorized, name, args)
			}
			next.ServeHTTP(w, r.WithContext(seam.WithPanelTools(r.Context(), invoke)))
		})
	}
}
