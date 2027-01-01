# Engine queries

`editchain_engine::queries::ChainQueries` reads recorded facts from one chain.
Workspace taxonomy, UI state, and controller interpretation belong to consumers.

Open a handle with `engine.queries()`, `ChainQueries::open(path)`, or
`ChainQueries::from_index(index)`. Reuse it: the handle owns the index checkpoint lock.

```rust
use editchain_engine::{OpId, queries::{ChainQueries, ContentField, ContentQuery, PageRequest}};

fn inspect(chain: &std::path::Path, revision: OpId) -> std::io::Result<()> {
    let mut queries = ChainQueries::open(chain)?;
    let _changes = queries.refresh()?;
    let _history = queries.history(None, PageRequest::default())?;
    let _matches = queries.search("error", None, PageRequest::default())?;
    let _content = queries.content(ContentQuery {
        operation: revision,
        field: ContentField::FileAfter,
    })?;
    let _diff = queries.diff(revision)?;
    let _meta = queries.operation_meta(revision)?;
    let _ancestors = queries.ancestors(revision, 100)?;
    Ok(())
}
```

## Queries

| Method | Returns |
| --- | --- |
| `history(key, page)` | Accepted operations, record references, and content availability. |
| `operation(id)` | One operation, or an explicit missing/conflicted result. |
| `record_variants(id)` | All original encoded variants, including conflicts. |
| `search(text, key, page)` | Case-sensitive literal matches with byte ranges and content gaps. |
| `content(ContentQuery)` | Exact bytes of a selected record field. |
| `diff(revision)` | A file revision's before/after content, recorded edit, and byte comparison. |
| `compare(before, after)` | A byte comparison between two selected fields. |
| `operation_meta(id)` | The operation and its metadata: actor/session records, direct parents, and relationships. |
| `ancestors(id, limit)` | A bounded parent walk, including missing/conflicted records and an unvisited frontier. |
| `relationships(entity, page)` | Recorded causal, annotation, session, and Git relationships. |
| `git(GitQuery, page)` | Commit observations and links for a repository and optional full OID. |

The CLI exposes `operation_meta(id)` as `editchain meta ID`.

The optional `IndexKey` filters history and search by recorded actor, scope, path,
parent, or content address. Full types and limits are in the
[Rust API source](../crates/editchain-engine/src/queries/mod.rs).

## Record references and missing content

Recorded facts carry a `record_ref: RecordRef { operation, record_hash }`. The hash
is BLAKE3 of the original encoded record. Match it against the `reference` of an
`EncodedRecord` from `record_variants(operation)` to retrieve the bytes. References
survive rebuilds and replay into another directory.

Lookups return `Found`, `Missing`, or `Conflicted`. Conflicted identities stay out
of accepted history; their original encoded variants remain available.
Parent and ancestor entries use `OperationLookup` to keep the requested ID alongside
its lookup result.

Content returns `Available(bytes)`, `NotRecorded` (no field value), `Missing`
(blob absent), `Corrupt`, or `Unresolvable`. Empty content is valid. Search reports
gaps for unavailable fields; an empty hit list does not cover those fields.

Diffs compare complete byte sequences, including binary files. A change is one
replacement range in each side. If either side is unavailable, the comparison is
`Unavailable`; any recorded patch remains accessible separately.

Causal walks follow only envelope parents. Git queries preserve recorded ref
snapshots and require a repository identity; they do not read current branches
or the working tree. Task status and authorship scores are consumer interpretations
of these recorded facts.

## Paging and refresh

`PageRequest` uses an exclusive `after: OpId` and scans 1–1000 candidate operations
(default 100) in operation-ID order. Follow `next_after` until it is `None`, even
when a filtered page is empty. This bounds operations, not content size.
`operation_meta` may scan the whole chain; use paged relationships for bounded reads.

Call `refresh()` to observe new records, conflicts, and late blobs. Use its change
IDs to update results: new imports can have IDs older than your page cursor.
After reopening or rebuilding, query again; refresh changes are not a durable
subscription.

Use `index().stats()` for conflict, undecodable-record, and incomplete-tail counts,
and `index().verify_integrity()` to audit storage. For unchanged records and content
availability, reopening, rebuilding, and replay preserve query results.

## Resuming a history scan

Use `ChainQueries::scan_history(chain, token, limit)` to keep an unfiltered
view across polls. Supply a stable, caller-selected `ChainId` for the logical
chain. Open the authorized directory for that binding before each poll.
A token tracks progress and grants no access to a chain.

1. Start with an empty staging view and `None`. The first page records the
   starting index revision. Pages walk accepted IDs in ascending order and
   describe them as `Added`. A full initial page may still be the last page.
2. Once the walk ends, the token continues from that **starting** revision.
   The journal includes late IDs below the cursor, conflict retractions and
   changes to content availability. A correction with a new ID is an addition.
3. Apply each `ScanChange` by its full operation ID. Upsert `current` when
   present and remove the ID when absent. The change kind describes the
   journal event. An earlier addition can already be disputed at the page
   revision. Repeated IDs and redelivered pages must be safe to apply.
4. If the view needs parents or payloads, read those with the same handle
   before refreshing or dropping it. Recheck dependents when a parent arrives.
   Persist the updated view and `page.next` together. Process pages in order
   and discard stale responses. Release the handle before waiting.
5. `complete` means the applied view has caught up to `page.revision`. Save
   the token even then. A later poll can observe more writes. With ongoing
   writes, successive pages can observe different revisions. Once writes stop,
   the view converges to a fresh read.

The limit is 1–1,000 identities per call. A page returns references and
availability, excluding payload bytes. Computing a record hash still reads
its encoding. Opening the index may also process pending writes and blobs.

Keep serialized tokens in trusted consumer storage. On `RebuildRequired`,
lost local rows or an unreadable token, start a new staging view with `None`.
Keep the last complete view until its replacement catches up. A rebuilt index
changes generation, and the journal retains only the last 100,000 changes.
Neither case requires rewriting the chain. A different caller binding or
invalid limit returns `InvalidInput`. On lock or I/O failure, keep the last
durable checkpoint and retry after recovery.

### Checkpoint rollback and recovery

A restored index can replay the same operations in a different batch order.
A journal position can then refer to a different operation even when the
generation is unchanged. Version 2 scan tokens include the position and
random 128-bit identity of the revision used to resolve the page. This
revision can be ahead of the next journal position or the initial walk's
starting revision. A refresh that advances the journal publishes one new
identity with its index root. Idle polls and reopening preserve it.

The index retains identities within the same 100,000-change window, including
the oldest resumable boundary. The first open of an older index adds an
identity for its current revision. A missing, expired or replaced identity
requires a new consumer view, even if replay produced the same operations.
Discard version 1 tokens and restart the walk. Existing record encodings
and the public `IndexRevision` representation are unchanged. The rollback
check applies to `scan_history`. Consumers of `changes_since` alone must
invalidate their own checkpoints after restoring an index.

During sustained writes a slow reader can repeatedly exceed retention.
Increase the page size within the limit or let writes settle before retrying.
Do not publish a partially rebuilt view. If an immutable blob was modified or
deleted externally, use `verify_integrity` and repair or rebuild before
trusting availability. Incremental refresh only rechecks unresolved content.
