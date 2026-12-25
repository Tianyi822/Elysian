package middleware

import (
	"errors"
	"net/http"

	"elysian/server/internal/applog"
	"elysian/server/internal/shared"
)

// 错误映射（go-plan §3.5，TS endpointErrorHandler 等价物）：EndpointGuardError /
// InvalidRequestError 按自带 Status 回 4xx（Message 原文回显），其余一切错误一律 500
//（服务端故障不伪装成 400）；响应体统一 {"error":"<中文消息>"}。每域路由器统一走
// EndpointErrorHandler，panic 经 recover 兜底同路径。

// EndpointErrorHandler 错误映射中间件：拦截 handler panic，受控业务/守卫错误按原类型
// 映射响应，未知 panic 一律脱敏回固定 500 并将值与堆栈落 panel.log；http.ErrAbortHandler
// 遵循 net/http 契约原样重新抛出。
func EndpointErrorHandler(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		defer func() {
			rec := recover()
			if rec == nil {
				return
			}
			if rec == http.ErrAbortHandler {
				panic(rec)
			}
			applog.Default().RecoveredPanic(r.Method+" "+r.URL.Path, rec)
			if err, ok := rec.(error); ok {
				var guard *shared.EndpointGuardError
				var invalid *shared.InvalidRequestError
				if errors.As(err, &guard) || errors.As(err, &invalid) {
					WriteError(w, err)
					return
				}
			}
			shared.SendError(w, http.StatusInternalServerError, "服务内部错误")
		}()
		next.ServeHTTP(w, r)
	})
}

// WriteError 按错误类型写出统一错误响应：自带 4xx 状态的业务/守卫错误按 Status 回显
// Message，其余一律 500。
func WriteError(w http.ResponseWriter, err error) {
	var guard *shared.EndpointGuardError
	var invalid *shared.InvalidRequestError
	switch {
	case errors.As(err, &guard):
		shared.SendError(w, guard.Status, guard.Message)
	case errors.As(err, &invalid):
		shared.SendError(w, invalid.Status, invalid.Message)
	default:
		shared.SendError(w, http.StatusInternalServerError, err.Error())
	}
}

// HandleError 将端点返回的错误接入统一响应映射。
func HandleError(endpoint func(http.ResponseWriter, *http.Request) error) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		if err := endpoint(w, r); err != nil {
			WriteError(w, err)
		}
	}
}

// Unavailable 写出固定的 503 回执；判定条件与挂载位置由各域负责。
func Unavailable(message string) http.HandlerFunc {
	return func(w http.ResponseWriter, _ *http.Request) {
		shared.SendError(w, http.StatusServiceUnavailable, message)
	}
}
