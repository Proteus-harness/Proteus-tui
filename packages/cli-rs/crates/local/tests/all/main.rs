//! Profile and journal compatibility contracts. Run all cases with
//! cargo test -p opencode-local --test all. The worker runs in this executable.

// The profile assertions build nested section values with the JSON macro.
#![recursion_limit = "512"]

mod support;

mod config_interop;
mod interop;
mod shared_files;
