package websites

import (
	"encoding/json"
	"errors"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
)

const accessRoot = "/var/log/elysian-websites"

func siteKey(s CaddyManagedSite) string {
	if s.Domain != "" {
		return s.Domain
	}
	return "elysian_" + s.ID
}
func caddyServers(config any) map[string]any {
	return object(object(object(object(config)["apps"])["http"])["servers"])
}

func staticHandlers(site CaddyManagedSite) []any {
	routes := []any{}
	route := func(match, handler map[string]any) {
		r := map[string]any{"handle": []any{handler}}
		if match != nil {
			r["match"] = []any{match}
		}
		routes = append(routes, r)
	}
	route(nil, map[string]any{"handler": "vars", "root": site.Root})
	route(nil, map[string]any{"handler": "log_append", "key": "path", "value": "{http.request.orig_uri.path}"})
	probe := map[string]any{"header": map[string]any{"X-Elysian-Probe": []string{site.ProbeToken}}}
	if site.ProbeToken != "" {
		route(probe, map[string]any{"handler": "vars", "log_skip": true})
	}
	if site.SPA {
		route(map[string]any{
			"method": []string{"GET", "HEAD"},
			"header": map[string]any{"Accept": []string{"*text/html*"}},
			"not": []any{probe, map[string]any{"path": []string{"/api", "/api/*", "/assets", "/assets/*", "/static", "/static/*"}},
				map[string]any{"path_regexp": map[string]string{"pattern": "[.][^/]+/?$"}},
				map[string]any{"file": map[string]any{"try_files": []string{"{http.request.uri.path}", "{http.request.uri.path}/"}}}},
		}, map[string]any{"handler": "rewrite", "uri": "/index.html"})
	}
	route(nil, map[string]any{"handler": "file_server", "index_names": []string{"index.html"}})
	return []any{map[string]any{"handler": "subroute", "routes": routes}}
}

func siteLogger(id string) map[string]any {
	fields := map[string]any{}
	for _, key := range []string{"request", "resp_headers", "bytes_read", "user_id", "size", "err_id", "err_trace", "error", "resp_header", "response_headers", "request_id", "tls", "trace"} {
		fields[key] = map[string]string{"filter": "delete"}
	}
	return map[string]any{
		"include": []string{"http.log.access.site_" + id},
		"writer":  map[string]any{"output": "file", "filename": filepath.Join(accessRoot, id, "access.log"), "roll_size_mb": 10, "roll_keep": 5, "roll_keep_days": 30, "roll_gzip": false, "mode": "0600"},
		"encoder": map[string]any{"format": "filter", "fields": fields, "wrap": map[string]any{"format": "json", "time_key": "", "message_key": "", "level_key": "", "name_key": "", "duration_format": "seconds"}},
	}
}

func addStaticConfig(raw []byte, sites []CaddyManagedSite) ([]byte, error) {
	var root map[string]any
	idx := 0
	for _, site := range sites {
		if site.Root == "" {
			idx++
			continue
		}
		if !safeDeploymentID(site.ID) || !filepath.IsAbs(site.Root) || strings.ContainsAny(site.Root, "{}") {
			return nil, errors.New("静态版本路径或项目标识无效")
		}
		if root == nil {
			if err := json.Unmarshal(raw, &root); err != nil {
				return nil, err
			}
		}
		servers := caddyServers(root)
		logger := "site_" + site.ID
		logs := object(object(root["logging"])["logs"])
		logs[logger] = siteLogger(site.ID)
		def := object(logs["default"])
		excludes, _ := def["exclude"].([]string)
		def["exclude"] = append(excludes, "http.log.access."+logger)
		if site.Domain == "" {
			servers[siteKey(site)] = map[string]any{
				"listen":          []string{"0.0.0.0:" + strconv.Itoa(site.Port)},
				"automatic_https": map[string]bool{"disable": true},
				"logs":            map[string]any{"default_logger_name": logger},
				"routes":          []any{map[string]any{"handle": staticHandlers(site)}}}
			continue
		}
		for _, name := range []string{caddyServerName, caddyRedirectServer} {
			server := object(servers[name])
			routes := server["routes"].([]any)
			if name == caddyServerName {
				object(routes[idx])["handle"] = staticHandlers(site)
			} else {
				r := object(routes[idx])
				r["handle"] = append([]any{map[string]any{"handler": "log_append", "key": "path", "value": "{http.request.orig_uri.path}"}}, r["handle"].([]any)...)
			}
			if server["logs"] == nil {
				server["logs"] = map[string]any{"skip_unmapped_hosts": true, "logger_names": map[string]any{}}
			}
			names := object(object(server["logs"])["logger_names"])
			names[site.Domain] = []string{logger}
		}
		idx++
	}
	if root == nil {
		return raw, nil
	}
	return marshalJSONCompact(root)
}

func staticApplied(config any, site CaddyManagedSite) bool {
	expected, err := BuildCaddyConfig([]CaddyManagedSite{site}, "")
	if err != nil {
		return false
	}
	ref := object(parseJSONValue(expected))
	logger := "site_" + site.ID
	if !reflect.DeepEqual(object(object(object(config)["logging"])["logs"])[logger], object(object(ref["logging"])["logs"])[logger]) {
		return false
	}
	servers := caddyServers(config)
	if site.Domain == "" {
		return reflect.DeepEqual(servers[siteKey(site)], caddyServers(ref)[siteKey(site)])
	}
	for _, name := range []string{caddyServerName, caddyRedirectServer} {
		server := object(servers[name])
		expectedServer := object(caddyServers(ref)[name])
		if !reflect.DeepEqual(server["listen"], expectedServer["listen"]) || !reflect.DeepEqual(object(object(server["logs"])["logger_names"])[site.Domain], []any{logger}) {
			return false
		}
		want := expectedServer["routes"].([]any)[0]
		routes, _ := server["routes"].([]any)
		found := 0
		for _, r := range routes {
			if reflect.DeepEqual(r, want) {
				found++
			}
		}
		if found != 1 {
			return false
		}
	}
	return true
}
