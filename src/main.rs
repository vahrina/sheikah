use clap::Parser;

mod args;
mod askpass;
mod cache;
mod clip;
mod commands;
mod config;
mod entry;
mod portable;
mod signal;
mod slate;
mod theme;
mod transfer;
mod ui;

#[cfg(test)]
mod tests;

fn main() {
    portable::init();
    signal::install();
    if let Some(dir) = askpass::invoked() {
        askpass::respond(&dir);
    }
    let cli = args::Cli::parse();
    ui::init_color();

    if let Err(e) = commands::run(cli) {
        eprintln!("{} {e:#}", ui::eerror("error:"));
        std::process::exit(1);
    }
}
