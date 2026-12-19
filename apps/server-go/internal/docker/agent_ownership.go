package docker

import (
	"context"

	"elysian/server/internal/shared"
)

func (a *AgentFacade) checkDomainExecOrUpdate(ctx context.Context, id string, exec bool) error {
	// 已授权的提交会核对登记。排队的 worker 会在派发前重新核对
	// 精确的 Engine 身份与不可变归属标签。
	if a.databaseContainers != nil {
		registered, err := a.databaseContainers.Registered(ctx, id)
		if err != nil {
			return err
		}
		if registered {
			if exec {
				return shared.InvalidRequest("数据库容器不支持执行任意命令；接管的容器需要任意命令时请先在数据库页解除接管")
			}
			return shared.InvalidRequest("数据库容器配置须通过所属领域处理")
		}
	}
	if a.websiteContainers != nil {
		registered, err := a.websiteContainers.Registered(ctx, id)
		if err != nil {
			return err
		}
		if registered {
			return shared.InvalidRequest("网站容器的配置与命令须通过所属领域处理")
		}
	}
	return nil
}
