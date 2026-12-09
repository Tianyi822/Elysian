package harness

import "time"

// Kept at this linker symbol for compatibility rollback builds.
var continuousPolicies = "enabled"

const (
	readOnlyAttempts             = 3
	transientModelRetries        = 2
	legacyNoProgressFailures     = 3
	evidenceToolFailures         = 3
	legacyToolFailures           = 1
	methodIsolationFailures      = 3
	diagnosisRounds              = 3
	completionChecks             = 3
	workerRestarts               = 3
	defaultWorkerIdleTimeout     = time.Minute
	recoveryRetryDelay           = time.Second
	recoverySecondRetryDelay     = 3 * time.Second
	recoveryRecheckInterval      = 2 * time.Minute
	legacyModelRetryAfterSeconds = 30
)

func modelBackoff(attempt int) time.Duration {
	delays := [...]time.Duration{15 * time.Second, 30 * time.Second, time.Minute, 2 * time.Minute, 5 * time.Minute}
	return delays[min(max(0, attempt-1), len(delays)-1)]
}

// Startup bounds apply to injected defaults. A persisted continuous Run
// can use zero for fields whose cumulative limit was lifted.
const (
	maxConcurrency            = 4
	maxSteps                  = 16
	maxInputBytes             = 64 * 1024
	maxResultBytes            = 256 * 1024
	minModelRequests          = 2
	maxModelRequests          = 16
	maxUserBytes              = 32 * 1024
	maxMemoryBytes            = 16 * 1024
	defaultModelResponseBytes = 2 * 1024 * 1024
	maxModelResponseBytes     = 4 * 1024 * 1024
)
