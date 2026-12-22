//! `anteria`: the program to double-click, for one person on their own computer (see
//! `anteria::desktop`). Servers run `anteria-server`.

fn main() -> std::process::ExitCode {
    anteria::start(anteria::desktop::Program::Anteria)
}
