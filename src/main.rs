use am::cli::{Cli, run};
use clap::Parser;

fn main() {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            let palette = am::ui::Palette::stderr();
            eprintln!(
                "{} {error:#}",
                palette.paint(am::ui::Style::BoldRed, "error:")
            );
            std::process::exit(1);
        }
    }
}
