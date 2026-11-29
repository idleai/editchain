//! A single typed analytics table. Only a complete native scan gets a footer.

mod row;

use std::{
    io::{self, IsTerminal, Write},
    path::Path,
    sync::Arc,
};

use arrow_schema::{FieldRef, Schema};
use parquet::{
    arrow::ArrowWriter,
    basic::Compression,
    file::{metadata::KeyValue, properties::WriterProperties},
};
use serde_arrow::{
    schema::{SchemaLike, TracingOptions},
    ArrayBuilder,
};
use tempfile::NamedTempFile;

use super::{require_chain, visit, Args, Cancellation, Failure, Result};
use row::Row;

pub(in crate::cli) fn run(chain: &Path, args: &Args, cancellation: &Cancellation) -> Result<()> {
    require_chain(chain)?;
    if let Some(path) = &args.output_file {
        let parent = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if parent.canonicalize()?.starts_with(chain.canonicalize()?) || path.try_exists()? {
            return Err(Failure::input(
                "Parquet destination must be a new file outside the chain",
            ));
        }
        let mut stage = NamedTempFile::new_in(parent)?;
        write(chain, args, cancellation, stage.as_file_mut())?;
        stage.as_file().sync_all()?;
        cancellation.check(chain)?;
        let _published = stage.persist_noclobber(path).map_err(|error| error.error)?;
        Ok(())
    } else if io::stdout().is_terminal() {
        Err(Failure::input(
            "Parquet is binary; redirect stdout or specify --output-file PATH",
        ))
    } else {
        write(chain, args, cancellation, io::stdout())
    }
}

fn failure(error: impl std::fmt::Display) -> Failure {
    Failure::new(1, format!("Parquet: {error}"))
}

fn write(
    chain: &Path,
    args: &Args,
    cancellation: &Cancellation,
    sink: impl Write + Send,
) -> Result<()> {
    let options = TracingOptions::default()
        .strings_as_large_utf8(false)
        .sequence_as_large_list(false)
        .bytes_as_large_binary(false);
    let fields = Vec::<FieldRef>::from_type::<Row>(options).map_err(failure)?;
    let mut batch = ArrayBuilder::from_arrow(&fields).map_err(failure)?;
    let props = WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .build();
    let mut writer =
        ArrowWriter::try_new(sink, Arc::new(Schema::new(fields)), Some(props)).map_err(failure)?;
    let mut rows = 0_usize;
    let mut bytes = 0_u64;
    let scan = visit(chain, cancellation, |operation, hash, length| {
        batch
            .push(Row::new(&operation, hash, length, args)?)
            .map_err(failure)?;
        rows = rows.saturating_add(1);
        bytes = bytes.saturating_add(length);
        if rows >= 8192 || bytes >= 16 * 1024 * 1024 {
            flush(&mut writer, &mut batch)?;
            rows = 0;
            bytes = 0;
        }
        Ok(())
    })?;
    if rows != 0 {
        flush(&mut writer, &mut batch)?;
    }
    cancellation.check(chain)?;
    for (name, value) in [
        ("editchain.scan.schema", "1".to_owned()),
        ("editchain.scan.accepted", scan.identities.len().to_string()),
        ("editchain.scan.duplicates", scan.duplicates.to_string()),
        ("editchain.scan.binary_bytes", scan.binary_bytes.to_string()),
    ] {
        writer.append_key_value_metadata(KeyValue::new(name.to_owned(), value));
    }
    let _footer = writer.close().map_err(failure)?;
    Ok(())
}

fn flush(writer: &mut ArrowWriter<impl Write + Send>, batch: &mut ArrayBuilder) -> Result<()> {
    writer
        .write(&batch.to_record_batch().map_err(failure)?)
        .map_err(failure)?;
    writer.flush().map_err(failure)
}
