//! Version one of the Spark-readable scan schema, derived from Rust types, not samples.

use editchain_engine::{
    activity::{Entity, Kind, Operation},
    Op, OpKind, Payload,
};
use parquet2::{
    error::Result as ParquetResult,
    schema::{types::ParquetType, Repetition},
};

use super::super::{byte_length, unsupported_schema, Args, Failure, Result};
use super::column::{Column, Field, Levels};

macro_rules! record {
    ($vis:vis struct $name:ident, $columns:ident { $($field:ident: $ty:ty,)+ }) => {
        #[derive(Default)]
        $vis struct $name { $($field: $ty,)+ }

        #[derive(Default)]
        $vis struct $columns { $($field: <$ty as Field>::Columns,)+ }

        impl $name {
            pub(super) fn fields() -> ParquetResult<Vec<ParquetType>> {
                Ok(vec![$(<$ty>::schema(stringify!($field), Repetition::Required)?,)+])
            }
        }

        impl Field for $name {
            type Columns = $columns;

            fn schema(name: &str, repetition: Repetition) -> ParquetResult<ParquetType> {
                Ok(ParquetType::from_group(name.into(), repetition, None, None, Self::fields()?, None))
            }

            fn push(columns: &mut $columns, value: Option<&Self>, levels: Levels) -> ParquetResult<()> {
                $(<$ty as Field>::push(&mut columns.$field, value.map(|row| &row.$field), levels)?;)+
                Ok(())
            }

            fn leaves(columns: $columns, output: &mut Vec<Column>) {
                $(<$ty>::leaves(columns.$field, output);)+
            }
        }
    };
}

record! { struct Endpoint, EndpointColumns {
    kind: String,
    id: String,
    repository: Option<String>,
} }

impl From<&Entity> for Endpoint {
    fn from(entity: &Entity) -> Self {
        let (kind, id, repository) = match entity {
            Entity::Operation(id) => ("Operation", id.to_string(), None),
            Entity::Item(id) => ("Item", id.to_string(), None),
            Entity::Git { repository, oid } => {
                ("Git", oid.to_hex(), Some(repository.0.to_string()))
            }
        };
        Self {
            kind: kind.into(),
            id,
            repository,
        }
    }
}

record! { struct PayloadField, PayloadColumns {
    field: String,
    storage: String,
    byte_length: u64,
    preview: Option<Box<[u8]>>,
} }

impl PayloadField {
    fn inline(field: String, bytes: &[u8], limit: usize) -> Self {
        let preview = (limit > 0).then(|| Box::from(bytes.get(..limit).unwrap_or(bytes)));
        Self {
            field,
            storage: "Inline".into(),
            byte_length: byte_length(bytes),
            preview,
        }
    }

    fn from_payload(field: String, payload: &Payload, limit: usize) -> Self {
        let (storage, length) = match payload {
            Payload::Inline(bytes) => return Self::inline(field, bytes, limit),
            Payload::Empty => ("Empty", 0),
            Payload::Blob(reference) => ("Blob", u64::from(reference.len)),
        };
        Self {
            field,
            storage: storage.into(),
            byte_length: length,
            preview: None,
        }
    }
}

record! { pub(super) struct Row, RowColumns {
    op_id: String,
    record_hash: String,
    binary_bytes: u64,
    kind: String,
    item_id: Option<String>,
    recorder_id: Option<String>,
    session_id: Option<String>,
    turn_id: Option<String>,
    author_id: Option<String>,
    time_ms: Option<u64>,
    sequence: Option<u64>,
    parent_ids: Vec<String>,
    cause_item_ids: Vec<String>,
    original_id: Option<String>,
    action: Option<String>,
    category: Option<String>,
    status: Option<String>,
    source_node: Option<String>,
    source_boot: Option<u32>,
    source_seq: Option<u64>,
    stored_provider: Option<String>,
    source_path: Option<String>,
    source_line: Option<u64>,
    native_sessions: Option<Vec<String>>,
    file_id: Option<String>,
    commit_sha: Option<String>,
    repository_id: Option<String>,
    link_from: Option<Endpoint>,
    link_to: Option<Vec<Endpoint>>,
    payloads: Vec<PayloadField>,
} }

impl Row {
    pub(super) fn new(op: &Op, hash: [u8; 32], length: u64, args: &Args) -> Result<Self> {
        let source = if let OpKind::Activity(record) = &op.kind {
            record.legacy.as_ref().and_then(|legacy| legacy.source)
        } else {
            op.source
        };
        let mut row = Self {
            op_id: op.id.to_string(),
            record_hash: blake3::Hash::from_bytes(hash).to_hex().to_string(),
            binary_bytes: length,
            time_ms: op.observed_unix_ms(),
            parent_ids: op.parent_ids().map(ToString::to_string).collect(),
            source_node: source.map(|pos| pos.node.0.to_string()),
            source_boot: source.map(|pos| pos.boot),
            source_seq: source.map(|pos| pos.seq),
            ..Self::default()
        };
        let limit = if matches!(&op.kind, OpKind::Activity(record) if matches!(record.kind, Kind::Original(_)))
        {
            args.original_preview_bytes
        } else {
            args.preview_bytes.unwrap_or(0)
        };
        let limit = usize::try_from(limit).map_err(|error| Failure::input(error.to_string()))?;
        if let OpKind::Activity(record) = &op.kind {
            row.activity(record, limit);
        } else if let OpKind::ChainStart(start) = &op.kind {
            row.kind = "ChainStart".into();
            row.payloads.push(PayloadField::inline(
                "ChainStart.Name".into(),
                &start.name,
                limit,
            ));
        } else {
            return Err(unsupported_schema());
        }
        Ok(row)
    }

    fn activity(&mut self, record: &Operation, limit: usize) {
        self.kind = format!("{:?}", record.kind.name());
        self.item_id = Some(record.item.to_string());
        self.recorder_id = Some(record.recorder.to_string());
        self.session_id = record.session.map(|id| id.to_string());
        self.turn_id = record.turn.map(|id| id.to_string());
        self.author_id = record.author.map(|id| id.to_string());
        self.sequence = record.sequence;
        self.cause_item_ids = record.causes.iter().map(ToString::to_string).collect();
        self.original_id = record
            .original
            .as_ref()
            .map(|origin| origin.operation.to_string());
        self.payloads = record
            .kind
            .fields()
            .into_iter()
            .map(|(field, payload)| {
                PayloadField::from_payload(format!("{}.{field:?}", self.kind), payload, limit)
            })
            .collect();
        match &record.kind {
            Kind::Session(value) => self.action = Some(format!("{:?}", value.action)),
            Kind::Turn(value) => {
                self.action = Some(format!("{:?}", value.action));
                self.status = value
                    .outcome
                    .as_ref()
                    .map(|outcome| format!("{:?}", outcome.status));
            }
            Kind::Message(value) => {
                self.action = Some(format!("{:?}", value.stage));
                self.category = Some(format!("{:?}", value.category));
                self.status = value
                    .outcome
                    .as_ref()
                    .map(|outcome| format!("{:?}", outcome.status));
            }
            Kind::Tool(value) => {
                self.action = Some(format!("{:?}", value.stage));
                self.status = value
                    .outcome
                    .as_ref()
                    .map(|outcome| format!("{:?}", outcome.status));
            }
            Kind::File(value) => {
                self.action = Some(format!("{:?}", value.action));
                self.file_id = Some(value.path.0.to_string());
            }
            Kind::Commit(value) => {
                self.commit_sha = Some(value.oid.to_hex());
                self.repository_id = Some(value.repository.0.to_string());
            }
            Kind::Note(value) => self.category = Some(format!("{:?}", value.category)),
            Kind::Author(value) => self.category = Some(format!("{:?}", value.role)),
            Kind::Link(value) => {
                self.action = Some(value.relation.clone());
                self.link_from = Some(Endpoint::from(&value.from));
                self.link_to = Some(value.to.iter().map(Endpoint::from).collect());
            }
            Kind::Original(value) => {
                self.stored_provider = Some(value.provider.clone());
                self.source_path = value.location.as_ref().map(|loc| loc.path.clone());
                self.source_line = value.location.as_ref().and_then(|loc| loc.record);
                self.native_sessions = Some(
                    value
                        .native
                        .iter()
                        .filter(|id| id.kind == "session")
                        .map(|id| id.value.clone())
                        .collect(),
                );
            }
        }
    }
}
