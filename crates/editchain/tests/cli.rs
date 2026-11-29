//! Process-level contracts for the engine CLI.

use editchain_cli_support as _;
#[cfg(not(feature = "parquet"))]
use parquetable as _;

#[cfg(test)]
#[path = "cli/cases.rs"]
mod tests;
