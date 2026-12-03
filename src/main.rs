mod cli;
#[cfg(feature = "terminal")]
mod terminal;

fn main() {
    std::process::exit(cli::main());
}
