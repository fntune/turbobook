pub mod agent_runtime;
pub mod analytics;
pub mod branches;
#[path = "client.rs"]
mod client_impl;
pub mod client {
    pub use crate::client_impl::*;
    pub(crate) use crate::client_impl::{
        binding, encode, encode_with_limit, encoded_size, lookup, receive, registry_lock, root,
        send, session_socket,
    };
    pub use crate::session::serve_if_requested;
}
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
pub mod ipc;
pub mod ipynb;
mod journal;
pub mod lsp;
pub mod mcp;
mod process;
pub mod protocol;
pub mod python;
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
