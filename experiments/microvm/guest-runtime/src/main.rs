//! devcroft's base runtime in the guest, dispatched on `argv[0]` exactly as the
//! native `devcroft` binary dispatches it. Started under any other name it
//! prints what it is and exits non-zero.

#[allow(dead_code)]
mod runtime;

fn main() {
    runtime::applets::dispatch_argv0();
    eprintln!(
        "devcroft guest runtime, generation {}: start it through a link named after a utility or `sh`",
        runtime::GENERATION
    );
    std::process::exit(2);
}
