pub mod client;
pub mod connections;
pub mod editor;
pub mod export;
pub mod feedback;
mod history;
pub mod ipynb;
mod journal;
pub mod lsp;
pub mod mcp;
pub mod protocol;
mod session;
pub mod storage;
mod worker;

pub fn verify(
    path: &std::path::Path,
    python: Option<&std::path::Path>,
) -> anyhow::Result<serde_json::Value> {
    session::verify(path, python)
}

pub use storage::{Notebook, StoredCell, absolute, state_dir, write_atomic};
