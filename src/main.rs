use std::process::ExitCode;

fn main() -> ExitCode {
    studio_queue::run(std::env::args_os().skip(1))
}
