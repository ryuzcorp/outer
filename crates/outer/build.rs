// `sqlx::migrate!` embeds `migrations/` at compile time, but cargo only tracks
// Rust sources: a change that adds a migration file and nothing else reuses the
// cached build and ships a binary without it (0008 did exactly that on the
// release builder's cached target dir). Rebuild whenever the directory changes.
fn main() {
    println!("cargo:rerun-if-changed=migrations");
}
