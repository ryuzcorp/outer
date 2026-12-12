//! One deploy: worktree materialization, `bun install`/`bun run build`,
//! wrangler config validation, D1 migrations, and `cello deploy`.
//!
//! The integration owner declares `pub mod deploy;` on the crate root; this
//! module owns everything under `src/deploy/`.

pub mod check;
pub mod manifest;
pub mod migrate;
pub mod pipeline;
pub mod sourcemaps;

pub use check::{CheckOutput, CheckStep};
pub use pipeline::{
    fail_interrupted, prune_old, scrub_interrupted_injections, DeployKind, DeployOutcome,
    DeployRoot, DeploySettings, Deployer, DrainRefused, PurgeTasks, Step,
};
