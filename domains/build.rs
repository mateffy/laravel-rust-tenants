//! Rebuilds the crate when its migrations change, because `migrations!` embeds them.

fn main() {
    println!("cargo::rerun-if-changed=database/migrations");
}
