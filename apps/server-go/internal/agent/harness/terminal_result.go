package harness

import (
	"context"

	hstate "elysian/server/internal/agent/harness/state"
)

func buildRunReport(ctx context.Context, q reportReader, r Run) (*RunReport, error) {
	if r.Report != nil {
		return r.Report, nil
	}
	calls, err := readView(ctx, q).RecoveryCalls(ctx, r.ID)
	if err != nil {
		return nil, err
	}
	ops, err := readView(ctx, q).ReportOperations(ctx, r.ID)
	if err != nil {
		return nil, err
	}
	return hstate.BuildRunReport(r, calls, ops), nil
}
