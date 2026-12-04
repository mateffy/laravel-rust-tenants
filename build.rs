//! Rebuilds the crate when the central migrations change, because `migrations!` embeds them.

fn main() {
    println!("cargo::rerun-if-changed=database/migrations");
}
