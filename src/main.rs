mod cli;
#[cfg(feature = "terminal")]
mod terminal;

fn main() {
    match turbobook::hosting::run_if_requested() {
        Ok(true) => {}
        Ok(false) => std::process::exit(cli::main()),
        Err(error) => {
            eprintln!("Turbobook host: {error:#}");
            std::process::exit(4);
        }
    }
}
