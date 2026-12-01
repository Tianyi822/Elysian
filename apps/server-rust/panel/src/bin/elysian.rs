fn main() -> std::process::ExitCode {
    match elysian_panel::startup::run(false) {
        Ok(code) => std::process::ExitCode::from(code as u8),
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}
