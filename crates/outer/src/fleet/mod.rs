//! One cello fleet per app: sandboxed builds, cgroup leaves, nft egress,
//! supervision and health.

pub mod cgroups;
pub mod egress;
pub mod health;
pub mod logs;
pub mod manager;
pub mod nft;
pub mod sandbox;
pub mod supervisor;
