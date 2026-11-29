package terminals

import "time"

const (
	TERMINAL_MAX_SESSIONS        = 5
	TERMINAL_MAX_ATTACHED        = 8                // 每会话接管连接数（含打开者），超额 1008
	TERMINAL_CONTROL_QUEUE       = 32               // 每连接控制队列，队满即断开该连接
	TERMINAL_INPUT_QUEUE_BLOCKS  = 256              // 每会话输入队列的块数上限
	TERMINAL_STALL_TIMEOUT       = 30 * time.Second // 未确认量停在上限如此即断开该连接
	TERMINAL_HANDSHAKE_TIMEOUT   = 10 * time.Second // 升级后首帧（open／attach）时限
	TERMINAL_FRAME_MAX_BYTES     = 8192
	TERMINAL_INPUT_MAX_BYTES     = 32 * 1024
	TERMINAL_DATA_MAX_BYTES      = 32 * 1024
	TERMINAL_CREDIT_BYTES        = 256 * 1024
	TERMINAL_REPLAY_BYTES        = 512 * 1024 // 每条会话的原始输出环形缓冲容量
	TERMINAL_REPLAY_BLOCK_BYTES  = 16 * 1024  // 环形缓冲的淘汰粒度，容量是它的整数倍
	TERMINAL_COLS                = 100
	TERMINAL_ROWS                = 30
	TERMINAL_LIMIT_REASON        = "并发终端会话已达上限（5）"
	TERMINAL_ATTACH_LIMIT_REASON = "同时接管的连接数已达上限（8）"
	TERMINAL_STALL_REASON        = "终端输出未能及时送达，连接已断开"
	TERMINAL_INTERRUPTED_REASON  = "终端连接中断"
	TERMINAL_ENDED_REASON        = "终端会话已结束"
	TERMINAL_UNAVAILABLE_MESSAGE = "真实终端仅在 Docker 容器内可用"
)

// The shell owns editing, prompts, history and pagers. Only explicit environment
// entries are passed, so panel credentials never become shell environment.
func buildPtyEnv(homeDir string, extra map[string]string) map[string]string {
	env := map[string]string{
		"HOME": homeDir,
		"PATH": homeDir + "/.bun/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
		"TERM": "xterm-256color",
		"LANG": "C.UTF-8",
	}
	for k, v := range extra {
		env[k] = v
	}
	// 保留本次 shell 的原生内存历史，退出时不向宿主历史文件持久化命令。
	env["HISTFILE"] = "/dev/null"
	return env
}
