package firewall

import (
	"context"

	"time"

	"elysian/server/internal/config"
	"elysian/server/internal/contract"
	"elysian/server/internal/firewall/dockerpolicy"
)

type dockerPortsResponse struct {
	Inventory string                         `json:"inventory"`
	Ports     []contract.DockerPublishedPort `json:"ports"`
	Guard     dockerGuardStatus              `json:"guard"`
}

type dockerGuardStatus = dockerpolicy.Status

func (deps Deps) dockerPorts(ctx context.Context) dockerPortsResponse {
	guard := make(chan dockerGuardStatus, 1)
	go func() {
		if deps.Mode != config.ModeBareMetal {
			guard <- dockerGuardStatus{State: "unsupported"}
			return
		}
		ctx, cancel := context.WithTimeout(ctx, 6*time.Second)
		defer cancel()
		guard <- dockerpolicy.New().GuardStatus(ctx)
	}()
	result := dockerPortsResponse{Inventory: "unavailable", Ports: []contract.DockerPublishedPort{}}
	if deps.PublishedPorts != nil {
		if ports, err := deps.PublishedPorts(ctx); err == nil {
			result.Inventory = "ready"
			if ports != nil {
				result.Ports = ports
			}
		}
	}
	result.Guard = <-guard
	return result
}
