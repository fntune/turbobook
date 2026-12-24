pub mod agent_runtime;
pub mod analytics;
pub mod branches;
pub mod client;
pub mod colab;
pub mod colab_forms;
pub mod connections;
pub mod drive;
pub mod editor;
pub mod export;
pub mod feedback;
pub mod guided;
mod history;
pub mod hosting;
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
