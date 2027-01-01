//! Infrastructure adapters for command snippets, workflows and suggestion sources.
//!
//! @author kongweiguang

mod builtin_snippets;
mod catalog;
mod snippet_import;
mod snippet_transfer_file;
mod snippets;
mod specs;
mod workflows;

pub use catalog::FileCommandCatalogRepository;
pub use snippet_transfer_file::SystemSnippetTransferFileAdapter;
pub use specs::StaticSpecSuggestionProvider;
pub mod suggestion_sources;
pub use suggestion_sources::{
    LocalCommandSuggestionProvider, RemoteCommandSuggestionProvider, RemoteSuggestionPolicy,
};
