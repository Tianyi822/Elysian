package tools

// ExecutionEvidence 是宿主拥有的证据，绝不能从错误字符串或外部工具的
// isError 标志推断。空字段表示未知。
type ExecutionEvidence struct {
	Execution  string `json:"execution,omitempty"` // not-started | finished | unknown
	Changes    string `json:"changes,omitempty"`   // none | confirmed | unknown
	Recovery   string `json:"recovery,omitempty"`  // correct | retry | verify | stop
	Stage      string `json:"stage,omitempty"`
	Suggestion string `json:"suggestion,omitempty"`
}

// TaskVerification 把只读核验绑定到原始派发。
// 核验器可以持久围栏未受理的请求，但绝不能重放它。
type TaskVerification struct {
	OperationID   string
	DispatchID    string
	Task          TaskReference
	Tool          string
	ToolVersion   string
	ArgumentsJSON string
}
