//! One finished code export: what the MCP tool and the console endpoint
//! return.
//!
//! The zip itself is built by Noite's archives API (stack spec §4.6: tree,
//! file, search, history, diff and archive reads are Noite's); the old
//! local zip builder and its store retention sweep were deleted with the
//! native backend.

/// One finished export: the archived commit, the presigned download URL,
/// and its size/expiry. `key` is the legacy store-object key and stays
/// empty on the hosted path.
#[derive(Debug, Clone)]
pub struct ExportOutcome {
    pub sha: String,
    pub key: String,
    pub bytes: u64,
    pub url: String,
    pub expires_at: String,
}
