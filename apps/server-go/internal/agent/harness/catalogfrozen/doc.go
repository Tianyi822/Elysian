// Package catalogfrozen keeps the published built-in Agent tool catalog as
// embedded, reviewable data. Historical entries are append-only and keyed by
// tool name plus the digest of the complete public schema. A historical
// operation is accepted only when its saved capability reconstructs that
// digest, its arguments pass the saved schema, and its handler version is
// explicitly listed in AcceptedCurrent.
//
// Update workflow:
//
//  1. Change the descriptor and bump Metadata.Version when changing its
//     contract or handler behavior. Same-version schema drift is rejected.
//  2. Run `go test ./internal/agent/harness -run TestCatalogFrozen -update`
//     from apps/server-go. Review the live and history JSON diff.
//  3. Add a new handler version to AcceptedCurrent only after reviewing the
//     frozen-handler contract and confirming that the handler still honors the
//     older operation semantics. Never remove or rewrite a published history
//     entry.
//  4. Run the frozen catalog and handler contract tests, then the repository's
//     Go development-container gate.
//
// The file tool templates are separate because their old root enum is a
// per-operation grant that was removed from the current descriptor. They are
// accepted only for legacy authorization snapshots and only when removing
// that enum yields an exact published template digest.
package catalogfrozen
