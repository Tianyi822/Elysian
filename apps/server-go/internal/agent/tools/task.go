package tools

// TaskReference 标识持久业务域任务，绝不是进程内句柄。
type TaskReference struct {
	Domain    string `json:"domain"`
	ID        string `json:"id"`
	RequestID string `json:"requestId"`
	Target    string `json:"target,omitempty"`
	Digest    string `json:"digest,omitempty"`
}

type Submission struct {
	Value any
	Task  TaskReference
}

type TaskStatus struct {
	Evidence  *ExecutionEvidence
	Outcome   TaskOutcome
	ErrorCode string
	State     string
	Terminal  bool
	Failed    bool
	Value     any
	Error     string
	Progress  *TaskProgress
}

// TaskOutcome 是执行证据，独立于业务域的展示状态。
type TaskOutcome string

const (
	TaskRunning   TaskOutcome = "running"
	TaskSucceeded TaskOutcome = "succeeded"
	TaskFailed    TaskOutcome = "failed"
	TaskUnknown   TaskOutcome = "unknown"
)

func (s TaskStatus) EffectiveOutcome() TaskOutcome {
	switch s.Outcome {
	case TaskRunning, TaskSucceeded, TaskFailed, TaskUnknown:
		return s.Outcome
	case "": // 兼容现有内部检查器；绝不能仅凭标签推断失败。
		if s.Terminal {
			if s.Failed {
				return TaskFailed
			}
			return TaskSucceeded
		}
		if s.State == "unknown" || s.State == "failed" || s.State == "interrupted" || s.State == "cancelled" {
			return TaskUnknown
		}
		return TaskRunning
	default:
		return TaskUnknown
	}
}

// TaskReconciliation 把管理决定绑定到不可变的受理回执。
type TaskReconciliation struct {
	ID              string        `json:"id"`
	OperationID     string        `json:"operationId"`
	Task            TaskReference `json:"task"`
	ArgumentsDigest string        `json:"argumentsDigest"`
	Decision        string        `json:"decision"`
	Evidence        string        `json:"evidence"`
	Tool            string        `json:"tool"`
	ArgumentsJSON   string        `json:"-"`
}

// TaskProgress 仅用于展示已接受域任务的进度，不构成完成或停止回执。
// 字节比例只表示 LayerID 对应的当前镜像层；缺少分母时不得估算百分比。
type TaskProgress struct {
	State        string   `json:"state"` // running 或 unknown
	Message      string   `json:"message"`
	UpdatedAt    string   `json:"updatedAt,omitempty"`
	LayerID      string   `json:"layerId,omitempty"`
	CurrentBytes *float64 `json:"currentBytes,omitempty"`
	TotalBytes   *float64 `json:"totalBytes,omitempty"`
}
