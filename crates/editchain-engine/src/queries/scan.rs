//! Resumable projection of accepted records using the index change journal.

use std::io;

use serde::{Deserialize, Serialize};

use super::{
    ChainQueries, ContentStatus, IndexChange, IndexChangeKind, IndexRevision, PageRequest,
    RecordRef,
};
use crate::{ChainId, OpId};

const VERSION: u8 = 2;

// Rows are resolved at the observed head, which can be ahead of both the
// initial snapshot baseline and the last delivered journal position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Publication {
    position: u64,
    id: [u8; 16],
}

/// Opaque progress for one caller-selected chain. Persist this with the rows
/// derived from a page. A token alone cannot reconstruct previously read rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanToken {
    version: u8,
    chain: ChainId,
    revision: IndexRevision,
    phase: Phase,
    #[serde(default)]
    observed: Option<Publication>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    // The revision stays at the beginning of the walk until every ID is visited.
    Snapshot(OpId),
    Changes,
}

/// Current metadata of one accepted record. Resolve its bytes separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanRecord {
    /// Full operation ID and digest of its original encoding.
    pub record_ref: RecordRef,
    /// Availability of external content at the page revision.
    pub content: Vec<ContentStatus>,
}

/// One reason to reconcile an operation with its current accepted state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanChange {
    /// Initial records use `Added`. Later changes follow journal order, including repeats.
    pub change: IndexChange,
    /// Upsert this value, or remove the ID for `None`. An earlier addition may
    /// already be disputed by the time this page is read.
    pub current: Option<ScanRecord>,
}

/// A bounded page of changes with a checkpoint for the next poll.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanPage {
    /// Revision used to resolve every change on this page.
    pub revision: IndexRevision,
    /// At most the requested number of identities, without payload bytes.
    pub changes: Vec<ScanChange>,
    /// Save after applying the entire page, including when caught up.
    pub next: ScanToken,
    /// The consumer has reached this page's revision after applying its changes.
    pub complete: bool,
}

/// Result of one poll. A journal gap must never appear as an empty final page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryScan {
    /// Apply the page to the consumer's view.
    Page(ScanPage),
    /// The index was rebuilt, the journal expired or the position is unsupported.
    /// Start a new view with no token and replace the old one once complete.
    RebuildRequired,
}

impl ChainQueries {
    /// Start with `None` and pass the returned token on subsequent polls. Supply
    /// the same logical chain binding on every call. The caller owns that binding.
    ///
    /// A scan walks accepted IDs, then reconciles changes since the first page.
    /// Each call observes the handle's latest successful refresh. Reopen between
    /// polls or call [`Self::refresh`] to see new writes. Completion is relative
    /// to the observed revision. Further writes can be read with the same token.
    ///
    /// # Errors
    /// Returns invalid input for a foreign chain or a limit outside 1–1000.
    /// On index or record read errors, keep the last successfully applied token.
    pub fn scan_history(
        &self,
        chain: ChainId,
        token: Option<&ScanToken>,
        limit: usize,
    ) -> io::Result<HistoryScan> {
        let request = PageRequest { after: None, limit }.validate()?;
        let Some(saved) = token else {
            return self.snapshot_page(chain, request, self.index.revision());
        };
        if saved.chain != chain {
            return Err(crate::invalid_input(
                "scan token belongs to a different chain",
            ));
        }
        if saved.version != VERSION {
            return Ok(HistoryScan::RebuildRequired);
        }
        let Some(observed) = saved.observed else {
            return Ok(HistoryScan::RebuildRequired);
        };
        if observed.position < saved.revision.position
            || self.index.publication_id(observed.position)? != Some(observed.id)
        {
            return Ok(HistoryScan::RebuildRequired);
        }
        match saved.phase {
            Phase::Snapshot(after) => {
                // A gap during the initial walk invalidates even a valid ID cursor.
                if saved.revision != self.index.revision()
                    && self.index.changes_since(&saved.revision, 1)?.is_none()
                {
                    return Ok(HistoryScan::RebuildRequired);
                }
                self.snapshot_page(
                    chain,
                    PageRequest {
                        after: Some(after),
                        ..request
                    },
                    saved.revision.clone(),
                )
            }
            Phase::Changes => {
                let Some(page) = self.index.changes_since(&saved.revision, limit)? else {
                    return Ok(HistoryScan::RebuildRequired);
                };
                self.scan_page(chain, page.changes, page.next, Phase::Changes)
            }
        }
    }

    fn snapshot_page(
        &self,
        chain: ChainId,
        request: PageRequest,
        baseline: IndexRevision,
    ) -> io::Result<HistoryScan> {
        let page = self.history_ids(None, request)?;
        let phase = page.next_after.map_or(Phase::Changes, Phase::Snapshot);
        let changes = page.items.into_iter().map(|operation| IndexChange {
            operation,
            kind: IndexChangeKind::Added,
        });
        self.scan_page(chain, changes, baseline, phase)
    }

    fn scan_page(
        &self,
        chain: ChainId,
        changes: impl IntoIterator<Item = IndexChange>,
        cursor: IndexRevision,
        phase: Phase,
    ) -> io::Result<HistoryScan> {
        let revision = self.index.revision();
        let position = revision.position;
        let id = self.index.publication_id(position)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "missing index publication")
        })?;
        let complete = phase == Phase::Changes && cursor == revision;
        let next = ScanToken {
            version: VERSION,
            chain,
            revision: cursor,
            phase,
            observed: Some(Publication { position, id }),
        };
        let changes = changes
            .into_iter()
            .map(|change| {
                let current = self.scan_record(change.operation)?;
                Ok(ScanChange { change, current })
            })
            .collect::<io::Result<_>>()?;
        Ok(HistoryScan::Page(ScanPage {
            revision,
            changes,
            next,
            complete,
        }))
    }

    fn scan_record(&self, id: OpId) -> io::Result<Option<ScanRecord>> {
        // Check acceptance first so a retraction never loads the disputed variants.
        let Some(content) = self.index.content(id)? else {
            return Ok(None);
        };
        let record_ref = Self::accepted_reference(&self.record_variants(id)?)?;
        Ok(Some(ScanRecord {
            record_ref,
            content,
        }))
    }
}
