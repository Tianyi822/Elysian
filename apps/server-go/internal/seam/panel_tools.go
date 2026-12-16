package seam

import (
	"context"
	"fmt"
)

type PanelTools func(context.Context, string, map[string]any) (any, error)
type panelToolsKey struct{}
type panelScopeKey struct{}

func WithPanelScope(ctx context.Context, id string) context.Context {
	return context.WithValue(ctx, panelScopeKey{}, id)
}
func PanelScope(ctx context.Context) string { s, _ := ctx.Value(panelScopeKey{}).(string); return s }

func WithPanelTools(ctx context.Context, call PanelTools) context.Context {
	return context.WithValue(ctx, panelToolsKey{}, call)
}

func PanelCall(ctx context.Context) PanelTools {
	call, _ := ctx.Value(panelToolsKey{}).(PanelTools)
	return call
}

// PanelRead keeps standalone domain routers usable without application wiring.
func PanelRead[T any](ctx context.Context, name string, local func() (T, error)) (T, error) {
	return PanelAction(ctx, name, nil, local)
}

func PanelAction[T any](ctx context.Context, name string, args map[string]any, local func() (T, error)) (T, error) {
	call := PanelCall(ctx)
	if call == nil {
		return local()
	}
	value, err := call(ctx, name, args)
	if err != nil {
		var zero T
		return zero, err
	}
	typed, ok := value.(T)
	if !ok {
		return typed, fmt.Errorf("面板工具 %s 的回执类型不符 (%T)", name, value)
	}
	return typed, nil
}
