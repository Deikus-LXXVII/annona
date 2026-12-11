fn main() {
    std::process::exit(annona::cli::run(std::env::args_os().collect()));
}
