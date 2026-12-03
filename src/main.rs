use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    match ostt::run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            ostt::error::print_error(&err);
            ostt::error::exit_code(&err)
        }
    }
}
