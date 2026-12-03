//go:build linux

// Build inside the archived Go module so this command uses the frozen supervisor.
package main

import (
	"context"
	"os"

	"elysian/server/internal/agent/execution"
)

func main() {
	if len(os.Args) != 2 || os.Args[1] != "agent-exec-supervisor" {
		os.Exit(2)
	}
	if err := execution.ServeSupervisor(context.Background(), os.Stdin, os.Stdout); err != nil {
		os.Exit(1)
	}
}
