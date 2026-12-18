use clap::Parser;
use tack::cli::{Cli, run};

fn main() {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            let palette = tack::ui::Palette::stderr();
            eprintln!(
                "{} {error:#}",
                palette.paint(tack::ui::Style::BoldRed, "error:")
            );
            std::process::exit(1);
        }
    }
}
