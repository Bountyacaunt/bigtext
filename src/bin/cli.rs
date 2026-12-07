//! `bigtext-cli`: BigText's tools for scripts, without a window (filter, levels, count, split,
//! stats, merge, convert). A console program, so scripts get its output and exit code on
//! every platform; `bigtext --filter …` runs the same commands.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = if args.is_empty() {
        // Called wrongly: the usage goes where errors go, so a script's output stays clean.
        eprint!("{}", bigtext::headless::USAGE);
        2
    } else if matches!(args[0].as_str(), "-h" | "--help") {
        print!("{}", bigtext::headless::USAGE);
        0
    } else if matches!(args[0].as_str(), "-V" | "--version") {
        println!("bigtext-cli {}", env!("CARGO_PKG_VERSION"));
        0
    } else {
        // The log formats saved in the app (File → Log formats) work here too.
        bigtext::settings_file::load_log_formats();
        bigtext::headless::run(
            &args,
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        )
    };
    std::process::exit(code);
}
