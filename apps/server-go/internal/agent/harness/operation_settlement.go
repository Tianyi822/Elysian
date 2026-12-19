package harness

import (
	"context"
)

// 回执结清以原子 call/finished 事件为证，包括
// 空正文的旧回执。重启中断不会发出此类事件。
func operationReceiptSettled(ctx context.Context, q rowReader, runID, callID string) (bool, error) {
	var settled bool
	err := readView(ctx, q).OperationReceiptSettled(ctx, runID, callID, &settled)
	return settled, err
}
