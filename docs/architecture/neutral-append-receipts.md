# Neutral append receipts

`PactAppendWriter::append_extensions(PactAppendExtensionBatch)` implements
`pact.append.extensions.v1`, separately from message-only `PactAppendBatch`.
The fields are `source`, `batch_id`, `expected`, `previous_checkpoint`,
`checkpoint`, and `records: Vec<PactExtensionRecord>`.

One native root publication contains the newly written ordered extension
records and the existing seven-field `PactAppendReceipt` (with optional receipt payload field
`request_content_digest`). `append_extensions` returns
`PactAppendExtensionOutcome`: `Committed(receipt)`,
`AlreadyCommitted(receipt)`, or `RecordsAlreadyPresent { version, row_ids }`,
with `.receipt()` returning `Option<&PactAppendReceipt>`. Receipt `row_ids`
names the ordered record IDs actually written by that transaction (omitting
records skipped as already present). The request digest is domain-separated by
`pactree.append.extensions.request.v1`; complete record fields, checkpoint
values and array ordering participate, while object keys are canonicalized and
expected generation/revision are excluded so exact retry remains valid after
later commits/repacking. Same-batch retry also accepts matching
`request_content_digest` (excluding write-time `created_at_ns`), with legacy
receipt fallback. Changed input under the same source/batch key conflicts.

Overlapping record IDs across batches are checked through the primary record
index: records already present with identical canonical content (excluding
`created_at_ns`) are skipped, while any record whose existing content differs
rejects the whole batch with `IdempotencyConflict` without overwriting anything.
When every record is already present across one or more prior transactions, no
revision is written, no receipt is created for `batch_id`, the source
checkpoint is not advanced, and `RecordsAlreadyPresent` is returned with the
current version and requested ordered IDs.

The native append receipt kind/schema/id prefix `pactree.append.` and receipt
index-key prefixes `batch:`, `source:`, and `row:` are reserved. Existing native
record/transaction/key limits apply to evidence plus receipt together. Empty
batches and malformed or reserved evidence are refused before publication. The
method has no message input or mixed-batch mode.

Neutral preparation emits no canonical context operations, content records,
message rows, lifecycle membership mutations, or derived-depth changes. It
preserves even hollow genesis containers. It loads branch scalars/membership
through bounded scratch history, not a hydrated ContextTree, and calls the same
locked, pinned, scratch-backed `publish` pipeline as message append. Publication
faults before the root are rejected; at/after the root they require reopen and
native exact-retry reconciliation. Native maintenance remains bounded and cannot
rewrite the receipt's logical version.

`PactFileReadHandle::extension` resolves record IDs; `extensions` pages by kind
and optional secondary key, ordered by revision/ordinal. Filter the consumer
kind to exclude native receipt rows. Generic `PactExtensionWriter` is not a
substitute: it lacks the append receipt/checkpoint/exact-retry contract.

Python binding details and runnable examples live in the sibling
`pactree-py/docs/append-extensions-contract.md`. Tests cover native fault points,
zero context operations/hydration, physical repacking, replay/conflict behavior,
strict Python inputs, and indexed pagination across reopen.
