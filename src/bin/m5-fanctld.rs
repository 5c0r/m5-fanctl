use std::process::ExitCode;

fn main() -> ExitCode {
    match m5_fanctl::run_service() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("m5-fanctld: {err}");
            ExitCode::FAILURE
        }
    }
}
