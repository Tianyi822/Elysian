package docker

import (
	"encoding/json"
	"reflect"
	"strings"
	"testing"

	"elysian/server/internal/contract"
	domaindocker "elysian/server/internal/docker"
)

func TestContainerInspectDetailProjectionTracksDomainJSON(t *testing.T) {
	domain := jsonFields(reflect.TypeFor[domaindocker.ContainerDetail]())
	for _, test := range []struct {
		version    string
		projection reflect.Type
	}{
		{"5", reflect.TypeFor[containerInspectV5]()},
		{"6", reflect.TypeFor[containerInspectV6]()},
	} {
		t.Run(test.version, func(t *testing.T) {
			projected := jsonFields(test.projection)
			for tag := range jsonFields(reflect.TypeFor[ContainerSummary]()) {
				delete(projected, tag)
			}
			for tag, source := range domain {
				target, ok := projected[tag]
				if !ok {
					t.Errorf("domain field %s needs an explicit projection decision", tag)
					continue
				}
				delete(projected, tag)
				switch tag {
				case "networks", "mounts":
					sourceFields, targetFields := jsonFields(source.Elem()), jsonFields(target.Elem())
					if test.version == "6" && tag == "mounts" {
						delete(sourceFields, "source,omitempty")
					}
					if !reflect.DeepEqual(sourceFields, targetFields) {
						t.Errorf("%s fields differ: domain=%v tool=%v", tag, sourceFields, targetFields)
					}
				default:
					if target != source {
						t.Errorf("%s type changed from %v to %v", tag, source, target)
					}
				}
			}
			if len(projected) != 0 {
				t.Errorf("unrecognized projected fields: %v", projected)
			}
		})
	}
}

func jsonFields(typ reflect.Type) map[string]reflect.Type {
	fields := map[string]reflect.Type{}
	for i := range typ.NumField() {
		field := typ.Field(i)
		tag := field.Tag.Get("json")
		if field.Anonymous && tag == "" {
			for embeddedTag, embeddedType := range jsonFields(field.Type) {
				fields[embeddedTag] = embeddedType
			}
		} else if field.IsExported() && tag != "-" {
			if tag == "" {
				tag = field.Name
			}
			fields[tag] = field.Type
		}
	}
	return fields
}

func TestContainerInspectDetailPreservesNilAndEmptyFields(t *testing.T) {
	for _, version := range []string{"5", "6"} {
		for _, empty := range []bool{false, true} {
			detail := domaindocker.ContainerDetail{}
			collection := "null"
			if empty {
				collection = "[]"
				if err := json.Unmarshal([]byte(`{"networks":[],"mounts":[],"envKeys":[],"exposure":[],"compose":{}}`), &detail); err != nil {
					t.Fatal(err)
				}
			}
			raw, err := json.Marshal(containerInspectDetail(ContainerSummary{}, detail, version))
			if err != nil {
				t.Fatal(err)
			}
			var fields map[string]json.RawMessage
			if err := json.Unmarshal(raw, &fields); err != nil {
				t.Fatal(err)
			}
			for _, name := range []string{"networks", "mounts", "envKeys", "exposure"} {
				if string(fields[name]) != collection {
					t.Errorf("v%s %s = %s, want %s", version, name, fields[name], collection)
				}
			}
			for _, name := range []string{"health", "program", "compose"} {
				if _, ok := fields[name]; ok {
					t.Errorf("v%s emitted empty optional field %s", version, name)
				}
			}
		}
	}
}

func TestDockerSuiteRegisteredInKardiaWithLocalDiscoveryMetadata(t *testing.T) {
	root, registry := install(t, Deps{Views: &fakeViews{}, Agent: &domaindocker.AgentFacade{}}, Config{})
	// 审计清单 24 项 - 已退役 5 项 + power/context_view/host_capacity；退役名仍注册但不再进新聊天白名单。
	if registry.Size() != 33 {
		t.Fatalf("Docker suite=%d", registry.Size())
	}
	for _, name := range []string{"docker_images_list", "docker_containers_list", "docker_container_inspect", "docker_image_inspect"} {
		d, ok := registry.Lookup(name)
		if !ok || len(d.SearchNames) == 0 || !d.Metadata.ReadOnly || d.Metadata.Exposure != "agent" || d.Metadata.Domain != "docker" {
			t.Fatalf("invalid read descriptor: %+v", d)
		}
		if strings.HasSuffix(name, "inspect") {
			if _, err := registry.Execute(root, name, nil); err == nil {
				t.Fatal("inspect accepted missing ID")
			}
			if _, err := registry.Execute(root, name, map[string]any{"id": strings.Repeat("c", 64)}); err == nil {
				t.Fatal("inspect bypassed unavailable authorized facade")
			}
		}
	}
}

func TestDockerSummaryProjectionDoesNotExposeSensitiveFields(t *testing.T) {
	secret := "private-env"
	value := contract.Container{ID: "public-id", Name: "public-name", Env: []contract.EnvPair{{Key: "TOKEN", Value: &secret}}, Command: "private-command", Volumes: []contract.VolumeMount{{HostPath: "/private/mount", ContainerPath: "/private"}}}
	raw, err := json.Marshal(containerSummary(value))
	if err != nil {
		t.Fatal(err)
	}
	for _, secret := range []string{"private-env", "private-command", "/private/mount", "volumes", "env", "command"} {
		if strings.Contains(string(raw), secret) {
			t.Fatalf("projection leaked %q: %s", secret, raw)
		}
	}
	if !strings.Contains(string(raw), "public-name") {
		t.Fatal("public identity missing")
	}
}
