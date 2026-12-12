//! Git-adjacent helpers for the hosted commit path. Noite owns app
//! repositories (stack spec §4.6); these modules hold only what Outer
//! still does locally: change-set validation/application against a
//! scratch repo (`commit`), staged-draft shapes (`drafts`), the exported
//! archive outcome (`export`), read-input validators (`local`), git
//! subprocess plumbing (`manifest`), and symbol extraction (`symbol`).

pub mod commit;
pub mod drafts;
pub mod export;
pub mod local;
pub mod manifest;
pub mod symbol;
pub use drafts::{DraftEdit, DraftInsert, DraftLineEdit, DraftMove, DraftOps, DraftWrite};
