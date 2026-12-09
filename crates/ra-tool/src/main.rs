//! ra-tool: exploration commands for the game's data and executable.

mod bink;
mod boot;
mod png;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(|s| s.as_str()) {
        Some("boot") => boot::run(&args[1..]),
        Some("bink") => bink::run(&args[1..]),
        _ => {
            eprintln!("usage: ra-tool boot GAMEDIR [--ms N] [--shot FILE] | bink FILE.bik --dll binkw32.dll");
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
