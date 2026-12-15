package panel

import (
	"context"
	"os"
	"path/filepath"
	"time"

	"elysian/server/internal/config"
	"elysian/server/internal/shared"
)

// RetryDownload 只重新下载下载阶段失败的预编译安装包：沿用原任务与已确认目标，
// 从下载阶段继续并跳过运行环境检查，保留同一任务身份、日志与进度。
func (m Manager) RetryDownload(ctx context.Context, id string) (Task, error) {
	var result Task
	if !idPattern.MatchString(id) {
		return result, shared.InvalidRequest("任务编号无效")
	}
	if !m.Enabled || !m.Host.Available() {
		return result, shared.Unavailable("仅支持 systemd 安装版，请先使用安装脚本完成维护能力引导")
	}
	err := m.Store.mutationGate(false, func() error {
		return m.Store.lock(func() error {
			rows, err := m.Store.records()
			if err != nil {
				return err
			}
			var target *taskRecord
			for i := range rows {
				if rows[i].ID == id {
					target = &rows[i]
					break
				}
			}
			if target == nil {
				return shared.NotFound("维护任务不存在")
			}
			// 同一任务的重新下载已受理但响应丢失时，直接返回当前任务，不重复派发。
			if taskActive(target.State) {
				result = target.Task
				return nil
			}
			if target.Kind != "update" || target.State != "failed" || target.FailedPhase != "downloading-release" {
				return shared.InvalidRequest("只有下载阶段失败的更新任务可以重新下载")
			}
			if target.UpdateChannel != ChannelRelease || target.UpdateDelivery != PrecompiledDelivery || !validSource(target.UpdateSource) || target.ReleaseTag == "" || !commitPattern.MatchString(target.TargetCommit) {
				return shared.InvalidRequest("该更新任务不支持重新下载")
			}
			if target.Activated || target.FirewallCaptured || target.PanelStopIntent || target.resourcesPending() {
				return shared.Conflict("更新已进入切换阶段，不能重新下载")
			}
			current, err := config.ReadPanelNetwork(m.Store.networkPath())
			if err != nil {
				return err
			}
			if current != target.OldPorts {
				return shared.Conflict("面板端口配置已变化，请重新检查更新")
			}
			for _, row := range rows {
				if row.ID == id {
					continue
				}
				if taskActive(row.State) || row.State == "recovery-failed" {
					return shared.Conflict("面板维护任务尚未完成，请等待或处理恢复错误")
				}
			}
			executable := m.Executable
			if executable == "" {
				executable, err = os.Executable()
				if err != nil {
					return err
				}
			}
			target.Worker = filepath.Join(m.Store.tasksDir(), id+".worker")
			if err = copyRegular(executable, target.Worker, 0700); err != nil {
				return err
			}
			now := time.Now().UTC()
			target.State = "queued"
			target.Phase = "downloading-release"
			target.RetryDownload = true
			target.Download = nil
			target.FailedPhase = ""
			target.Error = ""
			target.WorkerStatus = ""
			target.WorkerDead = false
			target.UpdatedAt = now
			if err = m.Store.save(*target); err != nil {
				_ = os.Remove(target.Worker)
				return err
			}
			m.Store.appendLog(id, now.Format(time.RFC3339)+" 重新下载安装包\n")
			dispatchCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 30*time.Second)
			defer cancel()
			if err = m.Host.Dispatch(dispatchCtx, target.Worker, id); err != nil {
				target.WorkerStatus = probeWorker(context.WithoutCancel(ctx), m.Host, id)
				if target.WorkerStatus == WorkerAlive {
					result = target.Task
					return nil
				}
				if target.WorkerStatus == WorkerUnknown {
					m.Store.appendLog(id, "维护服务派发结果暂未确认，保留任务等待核实："+err.Error()+"\n")
					if err = m.Store.save(*target); err != nil {
						return err
					}
					result = target.Task
					return nil
				}
				target.State = "failed"
				target.Phase = "finished"
				target.FailedPhase = "downloading-release"
				target.RetryDownload = false
				target.WorkerDead = true
				target.UpdatedAt = time.Now().UTC()
				target.Error = "维护服务启动失败：" + err.Error()
				if err = m.Store.save(*target); err != nil {
					return err
				}
				_ = os.Remove(target.Worker)
				result = target.Task
				return nil
			}
			result = target.Task
			return nil
		})
	})
	return result, err
}
