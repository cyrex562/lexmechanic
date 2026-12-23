pub mod adding;
pub mod annotations;
pub mod backend;
pub mod backup;
pub mod embed;
pub mod book;
pub mod cache;
pub mod catalogs;
pub mod categories;
pub mod change_log;
pub mod check_library;
pub mod checksums;
pub mod cli;
pub mod constants;
pub mod copy_to_library;
pub mod covers;
pub mod dedupe;
pub mod dedupe_exemptions;
pub mod dedupe_manual_groups;
pub mod library_folders;
pub mod naming;
pub mod organize;
pub mod rename_proposal;
pub mod retitle;
pub mod resolve;
pub mod pdf_similarity;
pub mod pdf_worker;
pub mod identifier_harvest;
pub mod proposals;
pub mod find_isbns;
pub mod filename_metadata;
pub mod match_metadata;
pub mod absorb;
pub mod enrich_batch;
pub mod custom_columns;
#[cfg(unix)]
mod device_monitor;
pub mod errors;
pub mod extra_files;
pub mod field_metadata;
pub mod drift;
pub mod fields;
pub(crate) mod field_feed;
pub(crate) mod run_journal;
#[cfg(test)]
mod field_feed_tests;
#[cfg(test)]
mod integrity_tests;
#[cfg(test)]
mod t26a_tests;
#[cfg(test)]
mod t29a_tests;
#[cfg(test)]
mod t29b_tests;
pub mod formatter_functions;
pub mod fts;
pub mod lazy;
pub mod legacy;
pub mod grouping;
pub mod junk_metadata;
pub mod import;
pub mod library;
pub mod library_check;
pub mod library_handle;
pub mod listeners;
pub mod locking;
pub mod merge;
pub mod mirror;
pub mod notes;
pub mod orphans;
#[cfg(unix)]
mod power_monitor;
pub mod scan;
pub mod scan_pipeline;
pub mod removal;
pub mod restore;
pub mod schema_upgrades;
pub mod search;
pub mod sqlite_extension;
pub mod storage_safety;
pub mod tables;
pub mod trash;
pub mod utils;
pub mod view;
pub mod write;

pub use book::Book;
pub use library::Library;
pub use library::LibraryError;
