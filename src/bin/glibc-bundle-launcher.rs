use glibc_bundle::{is_bundle, run_self};
use std::env;
use std::process;

fn main() {
    if is_bundle(&env::current_exe().unwrap_or_default()) {
        run_self();
    }
    eprintln!("glibc-bundle-launcher: not a glibc-bundle file");
    process::exit(2);
}
