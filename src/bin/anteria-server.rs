//! `anteria-server`: the Anteria server, configured by `ANTERIA_*` environment variables (see
//! `.env.example`), optionally read from a file with `--env FILE`.

fn main() -> std::process::ExitCode {
    anteria::start(anteria::desktop::Program::Server)
}
