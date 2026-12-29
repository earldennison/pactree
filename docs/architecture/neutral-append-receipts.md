# Neutral append receipts

`PactAppendWriter::append_extensions(PactAppendExtensionBatch)` implements
`pact.append.extensions.v1`, separately from message-only `PactAppendBatch`.
The fields are `source`, `batch_id`, `expected`, `previous_checkpoint`,
`checkpoint`, and `records: Vec<PactExtensionRecord>`.

One native root publication contains the ordered extension records and the
existing seven-field `PactAppendReceipt`. Receipt `row_ids` names ordered
record IDs. The request digest is domain-separated by
`pactree.append.extensions.request.v1`; complete record fields, checkpoint
values and array ordering participate. Object keys are canonicalized. Expected
generation/revision are excluded, so exact retry remains valid after later
commits/repacking. Changed input under the same source/batch key conflicts.

The native append receipt kind/schema/id prefix `pactree.append.` and receipt
index-key prefixes `batch:`, `source:`, and `row:` are reserved. Existing native
record/transaction/key limits apply to evidence plus receipt together. Empty
batches, overlapping record IDs, and malformed or reserved evidence are refused
before publication. The method has no message input or mixed-batch mode.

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
